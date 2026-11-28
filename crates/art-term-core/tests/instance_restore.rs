use art_term_core::openab::broker::{BrokerStatus, RestoreError, RestorePlan};

use art_term_core::{
    instance_mcp::DesktopProfile,
    openab::profiles::{ExportSelection, HostStore, ImportAction, ImportSelection, TransferKind},
    secret::{CredentialCipher, CredentialContext, Secret, SecretError},
};
use serde_json::{json, Value};
use std::sync::Arc;

struct Cipher;
impl CredentialCipher for Cipher {
    fn seal(&self, secret: &Secret, _: &CredentialContext) -> Result<Vec<u8>, SecretError> {
        Ok(secret.expose().as_bytes().to_vec())
    }
    fn unseal(&self, bytes: &[u8], _: &CredentialContext) -> Result<Secret, SecretError> {
        Secret::new(String::from_utf8(bytes.to_vec()).map_err(|_| SecretError::Storage)?)
    }
}
fn profile(id: &str, revision: u64, url: &str) -> DesktopProfile {
    DesktopProfile {
        id: id.into(),
        revision,
        name: "Fixture Screen".into(),
        mcp_url: url.into(),
        token_present: true,
    }
}
fn status(profile: &DesktopProfile, url: Option<&str>) -> Value {
    json!({"ok":true,"adapters":1,"targets":[{"id":profile.id,"revision":profile.revision,"generation":7}],"urls":[url]})
}
fn parsed(raw: &Value) -> BrokerStatus {
    BrokerStatus::parse_status(&raw.to_string()).unwrap()
}
fn resolve(raw: &Value, desktops: &[DesktopProfile]) -> Result<Option<RestorePlan>, RestoreError> {
    RestorePlan::resolve(&parsed(raw), desktops)
}
#[test]
fn actual_export_import_restores_both_directions_without_adopting_foreign_identity() {
    let root = tempfile::tempdir().unwrap();
    let source = HostStore::load(root.path().join("source.toml"), Arc::new(Cipher)).unwrap();
    let destination =
        HostStore::load(root.path().join("destination.toml"), Arc::new(Cipher)).unwrap();
    let original = source
        .save_desktop(
            None,
            None,
            "Fixture Screen".into(),
            "https://fixture.example.invalid/mcp".into(),
            Some(Secret::new("fictional-token".into()).unwrap()),
        )
        .unwrap();
    let payload = source
        .export_snapshot(
            &[ExportSelection {
                kind: TransferKind::Screen,
                id: original.id.clone(),
                expected_revision: original.revision,
            }],
            true,
        )
        .unwrap();
    let preview = destination.preview_import(payload).unwrap();
    let choices = preview
        .entries
        .iter()
        .map(|entry| ImportSelection {
            key: entry.key.clone(),
            action: ImportAction::Add,
            credential: None,
        })
        .collect();
    let imported = destination
        .apply_import(preview, choices)
        .unwrap()
        .desktops
        .remove(0);
    assert_ne!(imported.id, original.id);
    for (remote, local) in [(&original, &imported), (&imported, &original)] {
        let current = status(remote, Some(&remote.mcp_url));
        let plan = resolve(&current, std::slice::from_ref(local))
            .unwrap()
            .unwrap();
        assert_eq!(plan.profile(), local);
        assert_eq!(plan.expected_targets().len(), 1);
        assert_eq!(plan.expected_targets()[0].id, remote.id);
        assert_eq!(plan.expected_targets()[0].revision, remote.revision);
    }
}
#[test]
fn legacy_exact_identity_restores_but_unknown_identity_requires_explicit_selection() {
    let local = profile("local", 3, "https://fixture.example.invalid/mcp");
    assert!(resolve(&status(&local, None), std::slice::from_ref(&local))
        .unwrap()
        .is_some());
    let foreign = profile("foreign", 3, &local.mcp_url);
    assert_eq!(
        resolve(&status(&foreign, None), &[local]),
        Err(RestoreError::Unverifiable)
    );
}
#[test]
fn stale_revision_is_rejected_instead_of_clearing_live_broker() {
    let local = profile("local", 3, "https://fixture.example.invalid/mcp");
    let remote = profile("local", 2, &local.mcp_url);
    assert_eq!(
        resolve(&status(&remote, Some(&remote.mcp_url)), &[local]),
        Err(RestoreError::RevisionMismatch)
    );
}

#[test]
fn restore_completion_rejects_changed_profile_and_changed_broker() {
    let local = profile("local", 3, "https://fixture.example.invalid/mcp");
    let original = status(&local, Some(&local.mcp_url));
    let resolve = || {
        resolve(&original, std::slice::from_ref(&local))
            .unwrap()
            .unwrap()
    };
    assert_eq!(
        resolve().confirm(&parsed(&original), &local).unwrap(),
        local
    );
    for latest in [
        profile("local", 4, &local.mcp_url),
        profile("local", 3, "https://other.example.invalid/mcp"),
    ] {
        assert_eq!(
            resolve().confirm(&parsed(&original), &latest),
            Err(RestoreError::ProfileChanged)
        );
    }
    let mut changed = original.clone();
    changed["targets"][0]["generation"] = json!(8);
    assert_eq!(
        resolve().confirm(&parsed(&changed), &local),
        Err(RestoreError::TargetsChanged)
    );
    changed = original.clone();
    changed["targets"][0] = Value::Null;
    assert_eq!(
        resolve().confirm(&parsed(&changed), &local),
        Err(RestoreError::TargetsChanged)
    );
    changed = original.clone();
    changed["urls"][0] = json!("https://other.example.invalid/mcp");
    assert_eq!(
        resolve().confirm(&parsed(&changed), &local),
        Err(RestoreError::TargetsChanged)
    );
}
#[test]
fn unknown_ambiguous_mismatched_and_malformed_assignments_are_rejected() {
    let local = profile("local", 3, "https://fixture.example.invalid/mcp");
    let foreign = profile("foreign", 1, &local.mcp_url);
    let duplicate = profile("duplicate", 1, &local.mcp_url);
    assert_eq!(
        resolve(&status(&foreign, Some(&foreign.mcp_url)), &[]),
        Err(RestoreError::UnknownDesktop)
    );
    assert_eq!(
        resolve(
            &status(&foreign, Some(&foreign.mcp_url)),
            &[local.clone(), duplicate]
        ),
        Err(RestoreError::UnknownDesktop)
    );
    assert_eq!(
        resolve(
            &status(&local, Some("https://other.example.invalid/mcp")),
            std::slice::from_ref(&local)
        ),
        Err(RestoreError::SourceMismatch)
    );
    let valid = status(&local, Some(&local.mcp_url));
    for (key, value) in [
        ("adapters", json!(0)),
        ("targets", json!([null, valid["targets"][0]])),
        ("urls", json!([])),
        ("urls", json!(null)),
        ("urls", json!([3])),
        (
            "targets",
            json!([{"id":"local","revision":3,"generation":0}]),
        ),
    ] {
        let mut broken = valid.clone();
        broken[key] = value;
        assert!(
            BrokerStatus::parse_status(&broken.to_string()).is_err(),
            "accepted {broken}"
        );
    }
    assert!(resolve(
        &json!({"ok":true,"adapters":1,"targets":[null],"urls":[null]}),
        std::slice::from_ref(&local)
    )
    .unwrap()
    .is_none());
    // Adapters disagreeing on identity or mixing assigned/empty targets is
    // inconsistent rather than a parse failure.
    let mut mixed = valid.clone();
    mixed["adapters"] = json!(2);
    mixed["targets"] = json!([valid["targets"][0], null]);
    mixed["urls"] = json!([local.mcp_url, null]);
    assert_eq!(
        resolve(&mixed, std::slice::from_ref(&local)),
        Err(RestoreError::Inconsistent)
    );
    // An assignment without any URL and no local id match cannot be verified.
    assert_eq!(
        resolve(
            &json!({"ok":true,"adapters":1,"targets":[{"id":"ghost","revision":1,"generation":2}],"urls":[null]}),
            &[local]
        ),
        Err(RestoreError::Unverifiable)
    );
}
#[test]
fn serialized_status_preserves_modern_and_legacy_reply_shape() {
    let local = profile("local", 3, "https://fixture.example.invalid/mcp");
    // A modern reply keeps `ok` and its `urls` array.
    let modern = parsed(&status(&local, Some(&local.mcp_url)));
    let value = serde_json::to_value(modern).unwrap();
    assert_eq!(value["ok"], json!(true));
    assert_eq!(value["adapters"], json!(1));
    assert!(value["urls"].is_array());
    // A legacy reply that omitted `urls` re-serializes without the key
    // instead of emitting `urls: null`.
    let mut legacy = status(&local, Some(&local.mcp_url));
    legacy.as_object_mut().unwrap().remove("urls");
    let value = serde_json::to_value(parsed(&legacy)).unwrap();
    assert_eq!(value["ok"], json!(true));
    assert!(
        value.get("urls").is_none(),
        "legacy reply gained urls: {value}"
    );
}
#[test]
fn malformed_reply_shapes_are_rejected() {
    // serde's derived struct impl accepts sequence form; the broker
    // contract is the named-field object form only.
    for raw in [
        r#"[true,1,[null]]"#,
        r#"[{"ok":true,"adapters":1,"targets":[null]}]"#,
        r#"{"ok":true,"adapters":1,"targets":[["screen",1,2]],"urls":[null]}"#,
        r#"{"ok":true,"adapters":1,"targets":[{"id":"screen","revision":3,"generation":7,"extra":1}]}"#,
    ] {
        assert!(
            BrokerStatus::parse_status(raw).is_err(),
            "accepted malformed reply {raw}"
        );
    }
}
