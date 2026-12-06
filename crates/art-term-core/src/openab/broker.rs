//! Typed tools-broker control channel over the App-owned `instance_bridge.py`
//! helper Shell. The wire JSON stays byte-compatible with
//! `scripts/instance_bridge.py`; the public API never exposes
//! `serde_json::Value` and the configure payload (which carries the Screen
//! token) never sits in a public serializable struct.
use super::{
    api::{validate_session_name, AdminClient},
    ephemeral::{new_nonce, EphemeralShell, ShellOwnership},
    profiles::HostSnapshot,
    session::{OutputEvent, SessionBinding, SessionError, SessionHandle},
};
use crate::{
    model::{DesktopProfile, DesktopSnapshot},
    secret::Secret,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::watch;
use zeroize::Zeroizing;

/// One bounded deadline for the whole create→attach→exchange operation.
const OPERATION_DEADLINE: std::time::Duration = std::time::Duration::from_secs(60);
/// One bounded deadline for the framed READY→RESULT exchange itself.
const EXCHANGE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);
/// Base64 configure payload bound accepted by the helper framing.
const PAYLOAD_LIMIT: usize = 16384;
/// One reply line bound inside the framed region.
const LINE_LIMIT: usize = 65536;

/// A single broker control request. `Configure` borrows the snapshot so the
/// token exists only inside `encode_wire`'s `Zeroizing` buffer.
#[derive(Clone, Copy)]
pub enum BrokerCommand<'a> {
    Configure(&'a DesktopSnapshot),
    Current,
    Verify {
        expected_targets: &'a [BrokerTarget],
    },
    Clear,
}

/// Stable per-adapter assignment identity `{id, revision, generation}`.
/// Deserialization requires the named-field object form the broker emits;
/// serde's derived struct impl would also accept the sequence form
/// `["id",1,2]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrokerTarget {
    pub id: String,
    pub revision: u64,
    pub generation: u64,
}
impl Serialize for BrokerTarget {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Phase 2 echoed targets through `serde_json::Value` (BTreeMap), so
        // the verify wire carried keys sorted `generation,id,revision`.
        // Match those bytes exactly.
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(3))?;
        map.serialize_entry("generation", &self.generation)?;
        map.serialize_entry("id", &self.id)?;
        map.serialize_entry("revision", &self.revision)?;
        map.end()
    }
}
impl<'de> Deserialize<'de> for BrokerTarget {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        if !value.is_object() {
            return Err(serde::de::Error::custom("target must be an object"));
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            id: String,
            revision: u64,
            generation: u64,
        }
        let wire: Wire = serde_json::from_value(value).map_err(serde::de::Error::custom)?;
        Ok(Self {
            id: wire.id,
            revision: wire.revision,
            generation: wire.generation,
        })
    }
}

/// Validated aggregate broker reply: `ok == true`,
/// `targets.len() == adapters`, every present target has positive
/// `revision`/`generation`, and `urls` (omitted by older brokers) matches
/// the target count when present. Serialization reproduces the broker
/// reply shape — `ok`, `adapters`, `targets`, and `urls` only when the
/// broker actually sent it — so fixture drivers can echo it verbatim.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrokerStatus {
    adapters: usize,
    targets: Vec<Option<BrokerTarget>>,
    urls: Option<Vec<Option<String>>>,
}
impl Serialize for BrokerStatus {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Wire<'a> {
            ok: bool,
            adapters: usize,
            targets: &'a [Option<BrokerTarget>],
            #[serde(skip_serializing_if = "Option::is_none")]
            urls: Option<&'a [Option<String>]>,
        }
        Wire {
            ok: true,
            adapters: self.adapters,
            targets: &self.targets,
            urls: self.urls.as_deref(),
        }
        .serialize(serializer)
    }
}
#[derive(Deserialize)]
struct WireStatus {
    ok: bool,
    adapters: usize,
    targets: Vec<Option<BrokerTarget>>,
    #[serde(default, deserialize_with = "deserialize_urls")]
    urls: Option<Vec<Option<String>>>,
}
/// `urls` may be omitted by older brokers, but an explicit `null` is not a
/// valid reply: it would silently skip the per-adapter source check that
/// Phase 2 enforced on every reply carrying the field.
fn deserialize_urls<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<Option<String>>>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    if value.is_null() {
        return Err(serde::de::Error::custom(
            "urls must be an array when present",
        ));
    }
    serde_json::from_value(value)
        .map(Some)
        .map_err(serde::de::Error::custom)
}
impl BrokerStatus {
    /// Parse and boundary-validate one raw broker reply.
    pub fn parse_status(raw: &str) -> Result<Self, SessionError> {
        // The reply must be a JSON object: serde's derived struct impl
        // would also accept the sequence form (`[true,1,[null]]`).
        let value: serde_json::Value =
            serde_json::from_str(raw).map_err(|_| SessionError::Protocol)?;
        if !value.is_object() {
            return Err(SessionError::Protocol);
        }
        let wire: WireStatus = serde_json::from_value(value).map_err(|_| SessionError::Protocol)?;
        if !wire.ok || wire.targets.len() != wire.adapters {
            return Err(SessionError::Protocol);
        }
        for target in wire.targets.iter().flatten() {
            if target.revision == 0 || target.generation == 0 {
                return Err(SessionError::Protocol);
            }
        }
        if let Some(urls) = &wire.urls {
            if urls.len() != wire.targets.len() {
                return Err(SessionError::Protocol);
            }
        }
        Ok(Self {
            adapters: wire.adapters,
            targets: wire.targets,
            urls: wire.urls,
        })
    }
    /// Every adapter confirms the same selected desktop profile.
    pub fn confirms_profile(&self, profile: &DesktopProfile) -> bool {
        self.adapters > 0
            && self.targets.iter().all(|target| {
                target.as_ref().is_some_and(|target| {
                    target.id == profile.id && target.revision == profile.revision
                })
            })
    }
    /// The verify reply still matches the earlier observed assignment.
    pub fn matches_verified(&self, expected: &BrokerStatus) -> bool {
        self.adapters > 0 && self.adapters == expected.adapters && self.targets == expected.targets
    }
    /// Every adapter reports no assignment.
    pub fn is_cleared(&self) -> bool {
        self.targets.iter().all(Option::is_none)
    }
    /// Per-adapter assignment observed by this reply (for `Verify`).
    pub fn targets(&self) -> &[Option<BrokerTarget>] {
        &self.targets
    }
}

/// Why a broker assignment cannot be restored. Display is English-only;
/// embedding UIs map variants to their own localized text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestoreError {
    /// Adapters disagree or mix assigned and empty targets.
    Inconsistent,
    /// The local desktop revision differs from the assignment.
    RevisionMismatch,
    /// The broker source URL differs from the local desktop URL.
    SourceMismatch,
    /// The assignment carries no URL and matches no local desktop id.
    Unverifiable,
    /// No unique local desktop matches the assignment.
    UnknownDesktop,
    /// Broker targets changed between observation and confirmation.
    TargetsChanged,
    /// The local desktop profile changed between resolve and confirm.
    ProfileChanged,
}
impl std::fmt::Display for RestoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Inconsistent => "broker tool assignment is inconsistent",
            Self::RevisionMismatch => "broker assignment revision differs from the local desktop",
            Self::SourceMismatch => "broker assignment source differs from the local desktop",
            Self::Unverifiable => "broker assignment cannot be verified against local desktops",
            Self::UnknownDesktop => "broker assignment matches no unique local desktop",
            Self::TargetsChanged => "broker tool assignment changed during restore",
            Self::ProfileChanged => "local desktop profile changed during restore",
        })
    }
}
impl std::error::Error for RestoreError {}

/// A resolved restore candidate: the local profile to select, the exact
/// per-adapter targets to re-verify, and the broker observation that must
/// still hold at confirmation time.
#[derive(Debug, PartialEq)]
pub struct RestorePlan {
    profile: DesktopProfile,
    expected_targets: Vec<BrokerTarget>,
    broker_targets: Vec<Option<BrokerTarget>>,
    broker_urls: Option<Vec<Option<String>>>,
}
impl RestorePlan {
    /// Resolve a `current` broker reply against the local desktop catalog.
    /// `Ok(None)` means every adapter is unassigned.
    pub fn resolve(
        status: &BrokerStatus,
        desktops: &[DesktopProfile],
    ) -> Result<Option<Self>, RestoreError> {
        let targets = &status.targets;
        if targets.is_empty() || targets.iter().all(Option::is_none) {
            return Ok(None);
        }
        let first = targets[0].as_ref().ok_or(RestoreError::Inconsistent)?;
        if !targets.iter().all(|target| {
            target
                .as_ref()
                .is_some_and(|target| target.id == first.id && target.revision == first.revision)
        }) {
            return Err(RestoreError::Inconsistent);
        }
        let source_url = status
            .urls
            .as_ref()
            .and_then(|urls| urls.first())
            .and_then(|url| url.as_deref());
        if let Some(urls) = &status.urls {
            let consistent = match source_url {
                Some(expected) => urls.iter().all(|url| url.as_deref() == Some(expected)),
                None => urls.iter().all(Option::is_none),
            };
            if !consistent {
                return Err(RestoreError::Inconsistent);
            }
        }
        let profile = if let Some(local) = desktops.iter().find(|d| d.id == first.id) {
            if local.revision != first.revision {
                return Err(RestoreError::RevisionMismatch);
            }
            if source_url.is_some_and(|url| url != local.mcp_url) {
                return Err(RestoreError::SourceMismatch);
            }
            local.clone()
        } else {
            let Some(url) = source_url else {
                return Err(RestoreError::Unverifiable);
            };
            let mut matches = desktops.iter().filter(|d| d.mcp_url == url);
            let found = matches.next().ok_or(RestoreError::UnknownDesktop)?;
            if matches.next().is_some() {
                return Err(RestoreError::UnknownDesktop);
            }
            found.clone()
        };
        Ok(Some(Self {
            profile,
            expected_targets: targets
                .iter()
                .map(|target| target.clone().expect("uniform assignment checked"))
                .collect(),
            broker_targets: targets.clone(),
            broker_urls: status.urls.clone(),
        }))
    }
    pub fn profile(&self) -> &DesktopProfile {
        &self.profile
    }
    pub fn expected_targets(&self) -> &[BrokerTarget] {
        &self.expected_targets
    }
    /// Confirm the broker still holds the resolved assignment and the local
    /// profile is unchanged. Cancellation is the caller's own concern.
    pub fn confirm(
        self,
        current: &BrokerStatus,
        latest: &DesktopProfile,
    ) -> Result<DesktopProfile, RestoreError> {
        if current.targets != self.broker_targets || current.urls != self.broker_urls {
            return Err(RestoreError::TargetsChanged);
        }
        if *latest != self.profile {
            return Err(RestoreError::ProfileChanged);
        }
        Ok(self.profile)
    }
}

/// Encode one command into the exact JSON body `instance_bridge.py`
/// `configure()` consumes. Borrowed records serialize straight into a
/// `Zeroizing` buffer: the Screen token never exists as an owned
/// `serde_json::Value` copy outside zeroizing storage, and no intermediate
/// `String` holds it either. Field order matches the previous `json!`
/// output byte-for-byte.
fn encode_wire(command: &BrokerCommand<'_>) -> Zeroizing<Vec<u8>> {
    // Key order mirrors the previous `serde_json::json!` (BTreeMap-sorted)
    // bodies so the wire bytes are unchanged.
    #[derive(Serialize)]
    struct Configure<'a> {
        id: &'a str,
        name: &'a str,
        op: &'static str,
        revision: u64,
        token: &'a str,
        url: &'a str,
    }
    #[derive(Serialize)]
    struct Verify<'a> {
        expected_targets: &'a [BrokerTarget],
        op: &'static str,
    }
    #[derive(Serialize)]
    struct Named {
        op: &'static str,
    }
    let bound = match command {
        BrokerCommand::Configure(snapshot) => {
            // serde_json escapes each input byte to at most 6 output
            // bytes (`\uXXXX`); the fixed JSON syntax stays far below
            // the slack added here.
            6 * (snapshot.profile.id.len()
                + snapshot.profile.name.len()
                + snapshot.profile.mcp_url.len()
                + snapshot.token.expose().len())
                + 512
        }
        BrokerCommand::Verify { expected_targets } => {
            expected_targets
                .iter()
                .map(|target| 6 * target.id.len() + 160)
                .sum::<usize>()
                + 128
        }
        _ => 128,
    };
    let mut wire = Zeroizing::new(Vec::new());
    // Reserve the proven upper bound BEFORE any secret bytes are
    // written: without it a mid-write realloc would abandon an
    // allocation already holding plaintext token bytes that
    // `Zeroizing` cannot wipe.
    wire.reserve(bound);
    // Serializing these flat borrowed records into a Vec is infallible.
    match command {
        BrokerCommand::Configure(snapshot) => serde_json::to_writer(
            &mut *wire,
            &Configure {
                id: &snapshot.profile.id,
                name: &snapshot.profile.name,
                op: "configure",
                revision: snapshot.profile.revision,
                token: snapshot.token.expose(),
                url: &snapshot.profile.mcp_url,
            },
        )
        .expect("broker wire serialization is infallible"),
        BrokerCommand::Verify { expected_targets } => serde_json::to_writer(
            &mut *wire,
            &Verify {
                expected_targets,
                op: "verify",
            },
        )
        .expect("broker wire serialization is infallible"),
        BrokerCommand::Current => serde_json::to_writer(&mut *wire, &Named { op: "current" })
            .expect("broker wire serialization is infallible"),
        BrokerCommand::Clear => serde_json::to_writer(&mut *wire, &Named { op: "clear" })
            .expect("broker wire serialization is infallible"),
    }
    wire
}

/// Run one broker command on a fresh App-owned Shell and return the
/// validated aggregate status. The Shell is always shut down and deleted;
/// `cancel` aborts the exchange and the RAII drop still bounds the DELETE.
pub async fn execute<F, Fut>(
    api: &AdminClient,
    host: HostSnapshot,
    binding: &str,
    command: BrokerCommand<'_>,
    ownership: Arc<dyn ShellOwnership>,
    mut cancel: watch::Receiver<u64>,
    attach: F,
) -> Result<BrokerStatus, SessionError>
where
    F: FnOnce(SessionBinding, Secret, u64, u64) -> Fut,
    Fut: std::future::Future<Output = Result<SessionHandle, SessionError>>,
{
    validate_binding(binding)?;
    let payload = encode_wire(&command);
    // One absolute deadline covers create→attach→exchange; the exchange
    // keeps its own shorter cap but can never outlive the operation
    // deadline, and cleanup keeps a separate bounded budget.
    let deadline = tokio::time::Instant::now() + OPERATION_DEADLINE;
    let shell =
        EphemeralShell::open(api, host, ownership, attach, deadline, Some(&mut cancel)).await?;
    let raw = {
        let handle = shell.handle().ok_or(SessionError::Internal)?;
        let exchanging = exchange(handle, binding, payload.as_slice());
        tokio::pin!(exchanging);
        let exchange_deadline = deadline.min(tokio::time::Instant::now() + EXCHANGE_DEADLINE);
        tokio::select! {
            _ = cancel.changed() => Err(SessionError::Cancelled),
            result = tokio::time::timeout_at(exchange_deadline, &mut exchanging) => {
                result.map_err(|_| SessionError::Timeout).and_then(|result| result)
            }
        }
    };
    shell.close().await;
    raw
}
fn validate_binding(binding: &str) -> Result<(), SessionError> {
    validate_session_name(binding).map_err(Into::into)
}

/// Framed READY→payload→RESULT exchange with the `instance_bridge.py
/// control` helper. Byte-compatible with the retired `screenshot::configure`:
/// same launcher line, nonce markers, 4-byte big-endian base64 length frame
/// and bounded line scanning.
async fn exchange(
    handle: &SessionHandle,
    binding: &str,
    payload: &[u8],
) -> Result<BrokerStatus, SessionError> {
    exchange_with_nonce(handle, binding, payload, &new_nonce()).await
}
/// `exchange` with an explicit nonce so tests can forge the framed
/// markers deterministically.
pub(super) async fn exchange_with_nonce(
    handle: &SessionHandle,
    binding: &str,
    payload: &[u8],
    nonce: &str,
) -> Result<BrokerStatus, SessionError> {
    use base64::Engine;
    let command = format!("exec python3 \"$HOME/.local/share/art-term/tools/instance_bridge.py\" control --binding {binding} --nonce {nonce}\n");
    handle.write(command.as_bytes())?;
    let ready = format!("ARTTERM_TOOLS_READY:{nonce}");
    let result = format!("ARTTERM_TOOLS_RESULT:{nonce}:");
    let encoded = Zeroizing::new(base64::engine::general_purpose::STANDARD.encode(payload));
    if encoded.len() > PAYLOAD_LIMIT {
        return Err(SessionError::Capacity);
    }
    let mut buffer = Vec::new();
    let mut offset = 0;
    let mut sent = false;
    loop {
        let poll = handle.poll()?;
        let mut answer = None;
        for event in poll.events {
            match event {
                OutputEvent::Bytes {
                    bytes, start, end, ..
                } => {
                    if start != offset || end != start + bytes.len() as u64 {
                        return Err(SessionError::Protocol);
                    }
                    offset = end;
                    buffer.extend_from_slice(&bytes);
                    if buffer.len() > LINE_LIMIT {
                        return Err(SessionError::Capacity);
                    }
                    while let Some(n) = buffer.iter().position(|b| *b == b'\n') {
                        let line: Vec<_> = buffer.drain(..=n).collect();
                        let line = std::str::from_utf8(&line)
                            .map_err(|_| SessionError::Protocol)?
                            .trim_end_matches(['\r', '\n']);
                        if line == ready && !sent {
                            let mut frame = Zeroizing::new(Vec::with_capacity(encoded.len() + 4));
                            frame.extend_from_slice(&(encoded.len() as u32).to_be_bytes());
                            frame.extend_from_slice(encoded.as_bytes());
                            handle.write(&frame)?;
                            sent = true;
                        } else if let Some(json) = line.strip_prefix(&result) {
                            if !sent {
                                return Err(SessionError::Protocol);
                            }
                            // Every RESULT line is parsed as a typed
                            // BrokerStatus as consumed: a malformed line —
                            // bad JSON or a reply that fails boundary
                            // validation — fails the exchange even when a
                            // later line in the same poll carries a valid
                            // reply, so the outcome never depends on poll
                            // boundaries.
                            answer = Some(BrokerStatus::parse_status(json)?);
                        }
                    }
                }
                OutputEvent::Gap { .. } => return Err(SessionError::Protocol),
                _ => {}
            }
        }
        if poll.batch_id != 0 {
            handle.ack(poll.batch_id, 1)?;
        }
        if let Some(answer) = answer {
            return Ok(answer);
        }
        if let Some(ended) = poll.ended {
            return Err(ended);
        }
        handle.wait_output().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wire_bodies_match_the_phase2_byte_contract() {
        let targets = [BrokerTarget {
            id: "screen".into(),
            revision: 3,
            generation: 7,
        }];
        // Phase 2 echoed targets through `serde_json::Value` (BTreeMap), so
        // nested keys were sorted `generation,id,revision`.
        assert_eq!(
            String::from_utf8(
                encode_wire(&BrokerCommand::Verify {
                    expected_targets: &targets
                })
                .to_vec()
            )
            .unwrap(),
            r#"{"expected_targets":[{"generation":7,"id":"screen","revision":3}],"op":"verify"}"#
        );
        assert_eq!(
            String::from_utf8(encode_wire(&BrokerCommand::Current).to_vec()).unwrap(),
            r#"{"op":"current"}"#
        );
        assert_eq!(
            String::from_utf8(encode_wire(&BrokerCommand::Clear).to_vec()).unwrap(),
            r#"{"op":"clear"}"#
        );
        let snapshot = DesktopSnapshot {
            profile: DesktopProfile {
                id: "screen".into(),
                revision: 3,
                name: "Fixture".into(),
                mcp_url: "https://fixture.example/mcp".into(),
                token_present: true,
            },
            token: Secret::new("token-1".into()).unwrap(),
        };
        // Configure keys stay BTreeMap-sorted exactly like the retired
        // `json!` body.
        assert_eq!(
            String::from_utf8(encode_wire(&BrokerCommand::Configure(&snapshot)).to_vec()).unwrap(),
            r#"{"id":"screen","name":"Fixture","op":"configure","revision":3,"token":"token-1","url":"https://fixture.example/mcp"}"#
        );
    }

    fn target(id: &str, revision: u64, generation: u64) -> BrokerTarget {
        BrokerTarget {
            id: id.into(),
            revision,
            generation,
        }
    }
    fn assigned(id: &str) -> Option<BrokerTarget> {
        Some(target(id, 3, 7))
    }
    fn status(
        targets: Vec<Option<BrokerTarget>>,
        urls: Option<Vec<Option<String>>>,
    ) -> BrokerStatus {
        BrokerStatus {
            adapters: targets.len(),
            targets,
            urls,
        }
    }
    fn desktop(id: &str, revision: u64, url: &str) -> DesktopProfile {
        DesktopProfile {
            id: id.into(),
            revision,
            name: format!("Desk {id}"),
            mcp_url: url.into(),
            token_present: true,
        }
    }

    #[test]
    fn status_parse_requires_object_shape_and_valid_targets() {
        for raw in ["[]", "null", "true", "\"x\"", "42"] {
            assert!(BrokerStatus::parse_status(raw).is_err(), "accepted {raw}");
        }
        let parsed =
            BrokerStatus::parse_status(r#"{"ok":true,"adapters":1,"targets":[null]}"#).unwrap();
        assert!(parsed.is_cleared());
        for raw in [
            r#"{"ok":false,"adapters":1,"targets":[null]}"#,
            r#"{"ok":true,"adapters":2,"targets":[null]}"#,
            r#"{"ok":true,"adapters":1,"targets":[["s",1,2]]}"#,
            r#"{"ok":true,"adapters":1,"targets":[{"id":"s","revision":0,"generation":1}]}"#,
            r#"{"ok":true,"adapters":1,"targets":[{"id":"s","revision":1,"generation":0}]}"#,
            r#"{"ok":true,"adapters":1,"targets":[null],"urls":null}"#,
            r#"{"ok":true,"adapters":1,"targets":[null],"urls":[]}"#,
            r#"{"ok":true,"adapters":1,"targets":[null],"urls":["u","v"]}"#,
            r#"{"ok":true,"adapters":1,"targets":[null],"urls":[0]}"#,
        ] {
            assert!(BrokerStatus::parse_status(raw).is_err(), "accepted {raw}");
        }
        // `urls` omitted by older brokers stays valid; explicit null entries
        // inside the array are the "no source" marker.
        let parsed = BrokerStatus::parse_status(
            r#"{"ok":true,"adapters":2,"targets":[{"id":"s","revision":1,"generation":2},null],"urls":[null,"https://s.example/mcp"]}"#,
        )
        .unwrap();
        assert_eq!(parsed.adapters, 2);
        assert!(parsed.targets()[1].is_none());
    }

    #[test]
    fn broker_target_requires_the_named_field_object() {
        let parsed: BrokerTarget =
            serde_json::from_value(serde_json::json!({"id":"s","revision":1,"generation":2}))
                .unwrap();
        assert_eq!(parsed, target("s", 1, 2));
        for value in [
            serde_json::json!(["s", 1, 2]),
            serde_json::json!({"id":"s","revision":1,"generation":2,"extra":0}),
            serde_json::json!({"id":"s","revision":1}),
        ] {
            assert!(serde_json::from_value::<BrokerTarget>(value).is_err());
        }
    }

    #[test]
    fn status_helpers_compare_assignments() {
        let profile = desktop("screen-a", 3, "https://a.example/mcp");
        let assigned_status = status(vec![assigned("screen-a")], None);
        assert!(assigned_status.confirms_profile(&profile));
        assert!(!assigned_status.is_cleared());
        assert!(!assigned_status.confirms_profile(&desktop(
            "screen-b",
            3,
            "https://b.example/mcp"
        )));
        assert!(assigned_status.matches_verified(&assigned_status));
        let cleared = status(vec![None], None);
        assert!(cleared.is_cleared());
        assert!(!cleared.confirms_profile(&profile));
        assert!(!cleared.matches_verified(&assigned_status));
    }

    #[test]
    fn restore_plan_rejects_inconsistent_or_unverifiable_assignments() {
        // No assignment at all resolves to "nothing to restore".
        assert!(RestorePlan::resolve(&status(vec![], None), &[])
            .unwrap()
            .is_none());
        assert!(RestorePlan::resolve(&status(vec![None, None], None), &[])
            .unwrap()
            .is_none());
        let desktops = vec![desktop("screen-a", 3, "https://a.example/mcp")];
        // Mixed present/absent or divergent targets are inconsistent.
        for targets in [
            vec![assigned("screen-a"), None],
            vec![assigned("screen-a"), assigned("screen-b")],
            vec![
                Some(target("screen-a", 3, 7)),
                Some(target("screen-a", 4, 7)),
            ],
        ] {
            assert_eq!(
                RestorePlan::resolve(&status(targets, None), &desktops),
                Err(RestoreError::Inconsistent)
            );
        }
        // Divergent or partial source URLs are inconsistent too.
        let uniform = vec![assigned("screen-a"), assigned("screen-a")];
        for urls in [
            Some(vec![
                Some("https://a.example/mcp".to_string()),
                Some("https://b.example/mcp".to_string()),
            ]),
            Some(vec![Some("https://a.example/mcp".to_string()), None]),
        ] {
            assert_eq!(
                RestorePlan::resolve(&status(uniform.clone(), urls), &desktops),
                Err(RestoreError::Inconsistent)
            );
        }
        // A local id hit must agree on revision and, when the broker reports
        // a source URL, on the URL as well.
        let plan = RestorePlan::resolve(&status(vec![assigned("screen-a")], None), &desktops)
            .unwrap()
            .unwrap();
        assert_eq!(plan.profile().id, "screen-a");
        assert_eq!(
            plan.expected_targets(),
            [target("screen-a", 3, 7)].as_slice()
        );
        assert_eq!(
            RestorePlan::resolve(
                &status(vec![assigned("screen-a")], None),
                &[desktop("screen-a", 4, "https://a.example/mcp")]
            ),
            Err(RestoreError::RevisionMismatch)
        );
        assert_eq!(
            RestorePlan::resolve(
                &status(
                    vec![assigned("screen-a")],
                    Some(vec![Some("https://other.example/mcp".to_string())])
                ),
                &desktops
            ),
            Err(RestoreError::SourceMismatch)
        );
        // Without a local id the broker URL is the only way back: absent or
        // ambiguous matches cannot be restored.
        assert_eq!(
            RestorePlan::resolve(&status(vec![assigned("screen-b")], None), &desktops),
            Err(RestoreError::Unverifiable)
        );
        assert_eq!(
            RestorePlan::resolve(
                &status(
                    vec![assigned("screen-b")],
                    Some(vec![Some("https://missing.example/mcp".to_string())])
                ),
                &desktops
            ),
            Err(RestoreError::UnknownDesktop)
        );
        // URL fallback only runs when no local id matches: one desktop per
        // URL resolves, two desktops sharing it cannot.
        let twins = vec![
            desktop("screen-b", 3, "https://shared.example/mcp"),
            desktop("screen-c", 3, "https://shared.example/mcp"),
        ];
        assert_eq!(
            RestorePlan::resolve(
                &status(
                    vec![assigned("screen-x")],
                    Some(vec![Some("https://shared.example/mcp".to_string())])
                ),
                &twins
            ),
            Err(RestoreError::UnknownDesktop)
        );
        let plan = RestorePlan::resolve(
            &status(
                vec![assigned("screen-x")],
                Some(vec![Some("https://shared.example/mcp".to_string())]),
            ),
            &[desktop("screen-b", 3, "https://shared.example/mcp")],
        )
        .unwrap()
        .unwrap();
        assert_eq!(plan.profile().id, "screen-b");
    }

    #[test]
    fn restore_plan_confirm_requires_unchanged_broker_and_profile() {
        let desktops = vec![desktop("screen-a", 3, "https://a.example/mcp")];
        let observed = status(vec![assigned("screen-a")], None);
        let plan = RestorePlan::resolve(&observed, &desktops).unwrap().unwrap();
        let profile = plan.profile().clone();
        assert_eq!(plan.confirm(&observed, &profile).unwrap(), profile);
        // A different generation or a newly reported source URL both count
        // as the broker assignment having changed.
        for current in [
            status(vec![Some(target("screen-a", 3, 8))], None),
            status(
                vec![assigned("screen-a")],
                Some(vec![Some("https://a.example/mcp".to_string())]),
            ),
        ] {
            let plan = RestorePlan::resolve(&observed, &desktops).unwrap().unwrap();
            assert_eq!(
                plan.confirm(&current, &profile),
                Err(RestoreError::TargetsChanged)
            );
        }
        // The local profile moving under the plan is a separate failure.
        let plan = RestorePlan::resolve(&observed, &desktops).unwrap().unwrap();
        assert_eq!(
            plan.confirm(&observed, &desktop("screen-a", 4, "https://a.example/mcp")),
            Err(RestoreError::ProfileChanged)
        );
    }
}
