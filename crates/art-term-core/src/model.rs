//! Single domain model and validation truth source for all embedders.
//!
//! Pure value types and canonical input rules only — no network, no disk
//! IO, no `tokio`, no `openab` dependency. Disk and wire formats keep
//! their own strict private DTOs; these types never cross a storage or
//! protocol boundary by `serde(flatten)`.

use serde::{Deserialize, Serialize};

/// Fixed, non-secret validation failure. Messages never echo input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValidationError {
    InvalidOrigin,
    InvalidMcpUrl,
    InvalidProfileName,
    InvalidSessionName,
    InvalidIdentifier,
}
impl std::fmt::Display for ValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidOrigin => "invalid canonical HTTPS origin",
            Self::InvalidMcpUrl => "invalid canonical MCP URL",
            Self::InvalidProfileName => "invalid profile name",
            Self::InvalidSessionName => "invalid session name",
            Self::InvalidIdentifier => "invalid identifier",
        })
    }
}
impl std::error::Error for ValidationError {}

/// Canonical HTTPS origin: no path, userinfo, query or fragment.
pub fn canonical_origin(raw: &str) -> Result<String, ValidationError> {
    if raw.len() > 2048
        || raw.trim() != raw
        || raw.contains('\\')
        || raw.chars().any(char::is_control)
    {
        return Err(ValidationError::InvalidOrigin);
    }
    // Reject raw path/userinfo before URL normalization can erase hostile forms.
    let authority = raw
        .split_once("://")
        .ok_or(ValidationError::InvalidOrigin)?
        .1;
    let (authority, path) = authority.split_once('/').unwrap_or((authority, ""));
    if authority.contains('@') || !path.is_empty() {
        return Err(ValidationError::InvalidOrigin);
    }
    let url = url::Url::parse(raw).map_err(|_| ValidationError::InvalidOrigin)?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err(ValidationError::InvalidOrigin);
    }
    Ok(url.to_string())
}

/// Canonical MCP endpoint: HTTP/HTTPS with fixed `/mcp` path.
pub fn canonical_mcp_url(raw: &str) -> Result<String, ValidationError> {
    if raw.len() > 2048
        || raw.trim() != raw
        || raw.contains('\\')
        || raw.chars().any(char::is_control)
    {
        return Err(ValidationError::InvalidMcpUrl);
    }
    if raw
        .split_once("://")
        .is_none_or(|(_, rest)| rest.split('/').next().unwrap_or_default().contains('@'))
    {
        return Err(ValidationError::InvalidMcpUrl);
    }
    let u = url::Url::parse(raw).map_err(|_| ValidationError::InvalidMcpUrl)?;
    if !matches!(u.scheme(), "http" | "https")
        || u.host_str().is_none()
        || !u.username().is_empty()
        || u.password().is_some()
        || u.query().is_some()
        || u.fragment().is_some()
        || u.path() != "/mcp"
    {
        return Err(ValidationError::InvalidMcpUrl);
    }
    Ok(u.to_string())
}

/// Shared profile/screen name rule: non-empty, ≤ 128 UTF-8 bytes, already
/// trimmed, no control characters.
pub fn validate_profile_name(name: &str) -> Result<(), ValidationError> {
    if name.is_empty()
        || name.len() > 128
        || name.trim() != name
        || name.chars().any(char::is_control)
    {
        Err(ValidationError::InvalidProfileName)
    } else {
        Ok(())
    }
}

/// Runtime session name rule: 1–32 chars of `[a-z0-9-]`.
pub fn validate_session_name(name: &str) -> Result<(), ValidationError> {
    if !(1..=32).contains(&name.len())
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        Err(ValidationError::InvalidSessionName)
    } else {
        Ok(())
    }
}

/// Strict lowercase canonical UUID form check (`Uuid::to_string`
/// round-trip). This is a spelling predicate only — callers decide
/// which id forms each store accepts.
pub fn is_canonical_uuid(id: &str) -> bool {
    uuid::Uuid::parse_str(id).is_ok_and(|u| u.to_string() == id)
}

/// Legacy Host id slug: 1–32 chars, lowercase ASCII/digit, no leading hyphen.
pub fn is_legacy_slug(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 32
        && id
            .bytes()
            .enumerate()
            .all(|(i, b)| b.is_ascii_lowercase() || b.is_ascii_digit() || (i > 0 && b == b'-'))
}

/// Non-secret metadata shared by catalog entries and persisted Hosts.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CodingCli {
    pub id: String,
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
}
impl CodingCli {
    pub fn validate(&self) -> Result<(), ValidationError> {
        if !is_legacy_slug(&self.id) {
            return Err(ValidationError::InvalidIdentifier);
        }
        let name_ok = {
            let t = self.name.trim();
            !t.is_empty() && t.chars().count() <= 80 && !self.name.chars().any(char::is_control)
        };
        if !name_ok {
            return Err(ValidationError::InvalidProfileName);
        }
        if self.command.is_empty()
            || self.command.len() > 256
            || self.command.starts_with('-')
            || self.command.chars().any(char::is_control)
        {
            return Err(ValidationError::InvalidIdentifier);
        }
        if self.args.len() > 32
            || self
                .args
                .iter()
                .any(|a| a.len() > 1024 || a.chars().any(char::is_control))
        {
            return Err(ValidationError::InvalidIdentifier);
        }
        if self.command.len() + self.args.iter().map(String::len).sum::<usize>() > 8192 {
            return Err(ValidationError::InvalidIdentifier);
        }
        Ok(())
    }
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Category {
    Host,
    Agent,
}
/// Frozen desktop transport for a runtime origin. The only supported
/// route is the runtime Host's own authenticated `runtime-mcp` admin
/// API — there is deliberately no SSH fallback. Unknown wire values
/// are rejected at the deserialization boundary.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum DesktopTransport {
    #[serde(rename = "runtime-mcp")]
    RuntimeMcp,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ConnectionMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub category: Category,
    #[serde(default)]
    pub desktop_transport: Option<DesktopTransport>,
    #[serde(default)]
    pub coding_cli: Option<CodingCli>,
}
impl Default for ConnectionMetadata {
    fn default() -> Self {
        Self {
            display_name: None,
            category: Category::Host,
            desktop_transport: None,
            coding_cli: None,
        }
    }
}
impl ConnectionMetadata {
    /// `Some(runtime-mcp)` is the only supported desktop route.
    pub fn has_runtime_mcp(&self) -> bool {
        matches!(self.desktop_transport, Some(DesktopTransport::RuntimeMcp))
    }
    /// Raw stored-value validation — no normalization. The load path
    /// applies this to persisted metadata so the 20-char display-name
    /// bound covers the retained on-disk value.
    pub fn validate(&self) -> Result<(), ValidationError> {
        if let Some(name) = &self.display_name {
            if name.chars().count() > 20 || name.chars().any(char::is_control) {
                return Err(ValidationError::InvalidProfileName);
            }
        }
        if let Some(cli) = &self.coding_cli {
            cli.validate()?;
        }
        Ok(())
    }
    /// Trim `display_name`; a blank result becomes `None`.
    pub fn normalize_display_name(&mut self) {
        self.display_name = self
            .display_name
            .take()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());
    }
    /// Write-path entry: reject control characters on the RAW value
    /// first (trim would silently strip `\n`/`\t`), then normalize and
    /// validate — matching the historical add/update order exactly.
    pub fn normalize_and_validate(&mut self) -> Result<(), ValidationError> {
        if self
            .display_name
            .as_ref()
            .is_some_and(|v| v.chars().any(char::is_control))
        {
            return Err(ValidationError::InvalidProfileName);
        }
        self.normalize_display_name();
        self.validate()
    }
}

/// Persisted Host endpoint and capability metadata. Serialize-only
/// domain snapshot — disk/Wire formats never deserialize this type.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostProfile {
    pub id: String,
    pub revision: u64,
    pub name: String,
    pub base_url: String,
    pub credential_present: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<ConnectionMetadata>,
}
/// Immutable endpoint and native credential captured under the store lock.
#[derive(Debug)]
pub struct HostSnapshot {
    pub profile: HostProfile,
    pub credential: crate::secret::Secret,
}

/// Persisted instance-mcp desktop. Serialize-only domain snapshot — the
/// disk `DiskDesktop` DTO owns storage serde.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DesktopProfile {
    pub id: String,
    pub revision: u64,
    pub name: String,
    pub mcp_url: String,
    pub token_present: bool,
}
pub struct DesktopSnapshot {
    pub profile: DesktopProfile,
    pub token: crate::secret::Secret,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ConnectionKind {
    Host,
    Agent,
    Screen,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `https://<host>.test<path>` padded to exactly `total` bytes with
    /// dot-joined ≤63-byte labels, so the raw-length bound is exercised
    /// without tripping URL parser host rules.
    fn padded_https_url(path: &str, total: usize) -> String {
        let host_len = total - "https://".len() - ".test".len() - path.len();
        let label = "a".repeat(63);
        let mut host = String::new();
        while host.len() + label.len() + 1 <= host_len {
            host.push_str(&label);
            host.push('.');
        }
        host.push_str(&"b".repeat(host_len - host.len()));
        format!("https://{host}.test{path}")
    }

    #[test]
    fn canonical_origin_accepts_only_bare_https_origins() {
        assert_eq!(
            canonical_origin("https://example.test").unwrap(),
            "https://example.test/"
        );
        assert_eq!(
            canonical_origin("https://EXAMPLE.test:443").unwrap(),
            "https://example.test/"
        );
        assert_eq!(
            canonical_origin("https://[::1]:8443/").unwrap(),
            "https://[::1]:8443/"
        );
        for invalid in [
            "",
            "http://example.test",
            "wss://example.test",
            "https://user@example.test",
            "https://user:pass@example.test",
            "https://example.test/path",
            "https://example.test//",
            "https://example.test?x=1",
            "https://example.test#frag",
            "https://example.test\\",
            " https://example.test",
            "https://example.test ",
            "https://example.test\n",
            "https://",
            "not a url",
        ] {
            assert!(canonical_origin(invalid).is_err(), "accepted {invalid:?}");
        }
        // The raw-length bound is enforced before URL parsing: exactly
        // 2048 bytes passes, 2049 fails. The host is padded with
        // dot-joined ≤63-byte labels so URL parsing itself stays valid.
        assert!(canonical_origin(&padded_https_url("", 2048)).is_ok());
        assert!(canonical_origin(&padded_https_url("", 2049)).is_err());
        // The raw path check runs before URL normalization can erase
        // dot-segments or empty userinfo.
        for raw in ["https://@example.test", "https://example.test/."] {
            assert!(canonical_origin(raw).is_err(), "accepted {raw}");
        }
    }

    #[test]
    fn canonical_mcp_url_requires_http_scheme_and_fixed_mcp_path() {
        assert_eq!(
            canonical_mcp_url("https://desk.example/mcp").unwrap(),
            "https://desk.example/mcp"
        );
        // Plain HTTP is a syntax-level acceptance; the MCP client owns the
        // loopback/Tailnet trust decision.
        assert!(canonical_mcp_url("http://localhost:8080/mcp").is_ok());
        for invalid in [
            "",
            "https://desk.example/",
            "https://desk.example/mcp/",
            "https://desk.example/MCP",
            "https://desk.example/mcp?x=1",
            "https://desk.example/mcp#frag",
            "https://user@desk.example/mcp",
            "https://desk.example\\mcp",
            " https://desk.example/mcp",
            "https://desk.example/mcp\n",
            "ftp://desk.example/mcp",
        ] {
            assert!(canonical_mcp_url(invalid).is_err(), "accepted {invalid:?}");
        }
        // Same 2048-byte raw bound as canonical_origin.
        assert!(canonical_mcp_url(&padded_https_url("/mcp", 2048)).is_ok());
        assert!(canonical_mcp_url(&padded_https_url("/mcp", 2049)).is_err());
        assert!(canonical_mcp_url(&format!("https://{}.test/mcp", "a".repeat(2040))).is_err());
    }

    #[test]
    fn profile_names_are_bounded_trimmed_and_control_free() {
        assert!(validate_profile_name("Desk").is_ok());
        assert!(validate_profile_name(&"界".repeat(42)).is_ok()); // 126 bytes
        assert!(validate_profile_name(&"界".repeat(43)).is_err()); // 129 bytes
        for invalid in ["", " padded ", "has\ttab", "has\nnewline", "del\u{7f}"] {
            assert!(
                validate_profile_name(invalid).is_err(),
                "accepted {invalid:?}"
            );
        }
        assert!(validate_profile_name(&"a".repeat(128)).is_ok());
        assert!(validate_profile_name(&"a".repeat(129)).is_err());
    }

    #[test]
    fn session_names_follow_the_runtime_slug_rule() {
        let name32 = "a".repeat(32);
        let name33 = "a".repeat(33);
        assert!(validate_session_name("th2-0123456789abcdef01234567").is_ok());
        assert!(validate_session_name(&name32).is_ok());
        for invalid in [
            "",
            name33.as_str(),
            "Upper",
            "under_score",
            "dot.name",
            " space",
            "trailing ",
            "white space",
        ] {
            assert!(
                validate_session_name(invalid).is_err(),
                "accepted {invalid:?}"
            );
        }
    }

    #[test]
    fn identifier_predicates_match_their_contracts() {
        assert!(is_canonical_uuid("3f6b1c2e-8a4d-4e5f-9b7c-0d1e2f3a4b5c"));
        for invalid in [
            "3F6B1C2E-8A4D-4E5F-9B7C-0D1E2F3A4B5C",
            "3f6b1c2e8a4d4e5f9b7c0d1e2f3a4b5c",
            "{3f6b1c2e-8a4d-4e5f-9b7c-0d1e2f3a4b5c}",
            "",
        ] {
            assert!(!is_canonical_uuid(invalid), "accepted {invalid:?}");
        }
        let slug32 = "a".repeat(32);
        let slug33 = "a".repeat(33);
        for valid in ["abc", "a-b-c", "0", slug32.as_str()] {
            assert!(is_legacy_slug(valid), "rejected {valid:?}");
        }
        for invalid in ["", "-lead", "UPPER", "has space", slug33.as_str()] {
            assert!(!is_legacy_slug(invalid), "accepted {invalid:?}");
        }
    }

    fn cli() -> CodingCli {
        CodingCli {
            id: "codex".into(),
            name: "Codex".into(),
            command: "codex".into(),
            args: vec!["--yolo".into()],
        }
    }

    #[test]
    fn coding_cli_validation_covers_every_bound() {
        assert!(cli().validate().is_ok());
        let mut bad = cli();
        bad.id = "Codex".into();
        assert!(bad.validate().is_err());
        let mut bad = cli();
        bad.name = " ".into();
        assert!(bad.validate().is_err());
        let mut bad = cli();
        bad.name = "n".repeat(81);
        assert!(bad.validate().is_err());
        let mut bad = cli();
        bad.command = String::new();
        assert!(bad.validate().is_err());
        let mut bad = cli();
        bad.command = "-flag".into();
        assert!(bad.validate().is_err());
        let mut bad = cli();
        bad.command = "x".repeat(257);
        assert!(bad.validate().is_err());
        let mut bad = cli();
        bad.args = vec!["a".repeat(1025)];
        assert!(bad.validate().is_err());
        let mut bad = cli();
        bad.args = (0..33).map(|i| format!("a{i}")).collect();
        assert!(bad.validate().is_err());
        // The combined command+args byte bound is enforced last.
        let mut bad = cli();
        bad.command = "c".repeat(256);
        bad.args = vec!["a".repeat(1024); 8];
        assert!(bad.validate().is_err());
    }

    #[test]
    fn metadata_normalization_rejects_raw_controls_then_trims() {
        let mut metadata = ConnectionMetadata {
            display_name: Some("  Desk  ".into()),
            ..Default::default()
        };
        metadata.normalize_and_validate().unwrap();
        assert_eq!(metadata.display_name.as_deref(), Some("Desk"));
        let mut blank = ConnectionMetadata {
            display_name: Some("   ".into()),
            ..Default::default()
        };
        blank.normalize_and_validate().unwrap();
        assert!(blank.display_name.is_none());
        // Raw control characters are rejected before trimming can hide
        // them. The edge cases are the discriminating ones: `\t`, `\n`,
        // `\r` are Unicode whitespace, so without the pre-trim check
        // `trim()` would strip them and the value would validate —
        // deleting L247–253 must turn these red.
        for raw in [
            "\nDesk",
            "Desk\t",
            "\t",
            " \r\n",
            "\u{b}Desk",
            // Interior controls survive trim; validate() still rejects.
            "a\nb",
            "a\tb",
            "ok\u{7f}",
        ] {
            let mut metadata = ConnectionMetadata {
                display_name: Some(raw.into()),
                ..Default::default()
            };
            assert!(
                metadata.normalize_and_validate().is_err(),
                "accepted {raw:?}"
            );
        }
        // The stored-value bound is 20 chars and covers the retained value.
        let mut long = ConnectionMetadata {
            display_name: Some("界".repeat(20)),
            ..Default::default()
        };
        long.normalize_and_validate().unwrap();
        let mut over = ConnectionMetadata {
            display_name: Some("界".repeat(21)),
            ..Default::default()
        };
        assert!(over.normalize_and_validate().is_err());
        // An invalid nested CLI propagates through metadata validation.
        let mut bad_cli = ConnectionMetadata {
            coding_cli: Some(CodingCli {
                id: "Bad ID".into(),
                ..cli()
            }),
            ..Default::default()
        };
        assert!(bad_cli.normalize_and_validate().is_err());
    }
}
