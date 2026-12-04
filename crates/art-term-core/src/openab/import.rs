//! Store↔transfer coordination: snapshot export and transactional preview/apply import.
use super::{context, instance_profiles, HostStore, Record, MAX_HOSTS};
use crate::{
    model::{ConnectionMetadata, DesktopProfile, HostProfile},
    openab::{
        api::ApiError,
        transfer::{Entry, Payload, ScreenEntry},
    },
    secret::Secret,
};
use serde::{Deserialize, Serialize};

/// Opaque native owner of validated imported data and the complete store snapshot.
pub struct ImportPreview {
    payload: Payload,
    fingerprint: Option<Vec<u8>>,
    pub entries: Vec<ImportEntry>,
}
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TransferKind {
    #[default]
    Host,
    Screen,
}
/// How an imported entry matches the local store; serializes as the
/// same lowercase wire strings the Vue preview already consumes.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MatchStatus {
    New,
    Duplicate,
    Ambiguous,
}
impl MatchStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Duplicate => "duplicate",
            Self::Ambiguous => "ambiguous",
        }
    }
}
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportEntry {
    pub key: String,
    pub name: String,
    pub match_status: MatchStatus,
    #[serde(flatten)]
    pub details: ImportDetails,
}
#[derive(Clone, Debug, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum ImportDetails {
    Host {
        origin: String,
        metadata: ConnectionMetadata,
        has_credential: bool,
        target: Option<Box<HostProfile>>,
    },
    Screen {
        mcp_url: String,
        has_token: bool,
        target: Option<DesktopProfile>,
    },
}
impl ImportEntry {
    pub fn has_secret(&self) -> bool {
        match &self.details {
            ImportDetails::Host { has_credential, .. } => *has_credential,
            ImportDetails::Screen { has_token, .. } => *has_token,
        }
    }
}
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ImportAction {
    Add,
    Update,
    Skip,
}
pub struct ImportSelection {
    pub key: String,
    pub action: ImportAction,
    pub credential: Option<Secret>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExportSelection {
    #[serde(default)]
    pub kind: TransferKind,
    pub id: String,
    pub expected_revision: u64,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportResult {
    pub added: usize,
    pub updated: usize,
    pub skipped: usize,
    pub profiles: Vec<HostProfile>,
    pub desktops: Vec<DesktopProfile>,
}
impl HostStore {
    /// One lock, expected revisions, and no unseal at all for the public mode.
    pub fn export_snapshot(
        &self,
        selected: &[ExportSelection],
        include_credentials: bool,
    ) -> Result<Payload, ApiError> {
        if selected.is_empty() || selected.len() > MAX_HOSTS * 2 {
            return Err(ApiError::Capacity);
        }
        let guard = self.state.lock().map_err(|_| ApiError::StateChanged)?;
        self.ensure_source(&guard)?;
        let mut seen = std::collections::HashSet::new();
        let mut entries = Vec::new();
        let mut desktops = Vec::new();
        let desktop_records = if selected.iter().any(|s| s.kind == TransferKind::Screen) {
            guard.desktops.clone()
        } else {
            Vec::new()
        };
        let mut selections: Vec<_> = selected.iter().collect();
        selections.sort_by_key(|s| match s.kind {
            TransferKind::Host => (0, guard.hosts.iter().position(|r| r.profile.id == s.id)),
            TransferKind::Screen => (1, desktop_records.iter().position(|r| r.profile.id == s.id)),
        });
        for s in selections {
            if !seen.insert((s.kind as u8, &s.id)) {
                return Err(ApiError::Protocol);
            }
            if s.kind == TransferKind::Screen {
                let r = desktop_records
                    .iter()
                    .find(|r| r.profile.id == s.id && r.profile.revision == s.expected_revision)
                    .ok_or(ApiError::StateChanged)?;
                desktops.push(ScreenEntry {
                    name: r.profile.name.clone(),
                    mcp_url: r.profile.mcp_url.clone(),
                    token: if include_credentials {
                        Some(self.cipher.unseal(
                            &r.token_ciphertext,
                            &instance_profiles::desktop_context(&r.profile),
                        )?)
                    } else {
                        None
                    },
                });
                continue;
            }
            let r = guard
                .hosts
                .iter()
                .find(|r| r.profile.id == s.id && r.profile.revision == s.expected_revision)
                .ok_or(ApiError::StateChanged)?;
            entries.push(Entry {
                name: r.profile.name.clone(),
                origin: r.profile.base_url.clone(),
                metadata: r.profile.metadata.clone().unwrap_or_default(),
                credential: if include_credentials && !r.ciphertext.is_empty() {
                    Some(self.cipher.unseal(&r.ciphertext, &context(&r.profile))?)
                } else {
                    None
                },
            });
        }
        let mut payload = Payload { entries, desktops };
        payload.normalize_and_validate()?;
        Ok(payload)
    }
    pub fn preview_import(&self, mut payload: Payload) -> Result<ImportPreview, ApiError> {
        payload.normalize_and_validate()?;
        let guard = self.state.lock().map_err(|_| ApiError::StateChanged)?;
        self.ensure_source(&guard)?;
        let hosts: Vec<_> = guard.hosts.iter().map(|r| r.profile.clone()).collect();
        let fingerprint = guard.fingerprint.clone();
        let mut entries: Vec<_> = payload
            .entries
            .iter()
            .map(|e| {
                let matches: Vec<_> = hosts.iter().filter(|p| p.base_url == e.origin).collect();
                ImportEntry {
                    key: uuid::Uuid::new_v4().to_string(),
                    name: e.name.clone(),

                    match_status: match matches.len() {
                        0 => MatchStatus::New,
                        1 => MatchStatus::Duplicate,
                        _ => MatchStatus::Ambiguous,
                    },
                    details: ImportDetails::Host {
                        origin: e.origin.clone(),
                        metadata: e.metadata.clone(),
                        has_credential: e.credential.is_some(),
                        target: if matches.len() == 1 {
                            Some(Box::new(matches[0].clone()))
                        } else {
                            None
                        },
                    },
                }
            })
            .collect();
        if !payload.desktops.is_empty() {
            let local = guard.desktops.clone();
            for e in &payload.desktops {
                let matches: Vec<_> = local
                    .iter()
                    .filter(|r| r.profile.mcp_url == e.mcp_url)
                    .collect();
                entries.push(ImportEntry {
                    key: uuid::Uuid::new_v4().to_string(),
                    name: e.name.clone(),
                    match_status: match matches.len() {
                        0 => MatchStatus::New,
                        1 => MatchStatus::Duplicate,
                        _ => MatchStatus::Ambiguous,
                    },
                    details: ImportDetails::Screen {
                        mcp_url: e.mcp_url.clone(),
                        has_token: e.token.is_some(),
                        target: if matches.len() == 1 {
                            Some(matches[0].profile.clone())
                        } else {
                            None
                        },
                    },
                });
            }
        }
        Ok(ImportPreview {
            payload,
            fingerprint,
            entries,
        })
    }
    /// Entire validation/sealing/save is a single records critical section.
    /// Caller consumes the native preview exactly once and grants commit before entering here.
    pub fn apply_import(
        &self,
        preview: ImportPreview,
        selected: Vec<ImportSelection>,
    ) -> Result<ImportResult, ApiError> {
        if selected.len() > MAX_HOSTS * 2 {
            return Err(ApiError::Capacity);
        }
        let mut guard = self.state.lock().map_err(|_| ApiError::StateChanged)?;
        self.ensure_source(&guard)?;
        if guard.fingerprint != preview.fingerprint {
            return Err(ApiError::StateChanged);
        }
        let mut choices = std::collections::HashMap::new();
        for s in selected {
            if !preview.entries.iter().any(|e| e.key == s.key)
                || choices.insert(s.key.clone(), s).is_some()
            {
                return Err(ApiError::Protocol);
            }
        }
        let mut candidate = guard.clone();
        let mut result = ImportResult {
            added: 0,
            updated: 0,
            skipped: 0,
            profiles: Vec::new(),
            desktops: Vec::new(),
        };
        for (mut entry, info) in preview.payload.entries.into_iter().zip(&preview.entries) {
            let Some(choice) = choices.remove(&info.key) else {
                result.skipped += 1;
                continue;
            };
            if choice.action == ImportAction::Skip {
                result.skipped += 1;
                continue;
            }
            if info.match_status == MatchStatus::Ambiguous {
                return Err(ApiError::Protocol);
            }
            let ImportDetails::Host { target, .. } = &info.details else {
                return Err(ApiError::Protocol);
            };
            let (mut profile, index, old_secret) = match (choice.action, target.clone()) {
                (ImportAction::Add, None) if info.match_status == MatchStatus::New => (
                    HostProfile {
                        id: uuid::Uuid::new_v4().to_string(),
                        revision: 1,
                        name: entry.name,
                        base_url: entry.origin,
                        credential_present: true,
                        metadata: Some(entry.metadata),
                    },
                    None,
                    None,
                ),
                (ImportAction::Update, Some(old))
                    if info.match_status == MatchStatus::Duplicate =>
                {
                    let index = candidate
                        .hosts
                        .iter()
                        .position(|r| r.profile == *old)
                        .ok_or(ApiError::StateChanged)?;
                    let secret = if entry.credential.is_none()
                        && !candidate.hosts[index].ciphertext.is_empty()
                    {
                        Some(
                            self.cipher
                                .unseal(&candidate.hosts[index].ciphertext, &context(&old))?,
                        )
                    } else {
                        None
                    };
                    (
                        HostProfile {
                            id: old.id,
                            revision: old.revision.checked_add(1).ok_or(ApiError::StateChanged)?,
                            name: entry.name,
                            base_url: entry.origin,
                            credential_present: true,
                            metadata: Some(entry.metadata),
                        },
                        Some(index),
                        secret,
                    )
                }
                _ => return Err(ApiError::Protocol),
            };
            // Supplemental credentials are only meaningful for public new entries.
            if choice.credential.is_some() && (index.is_some() || entry.credential.is_some()) {
                return Err(ApiError::Protocol);
            }
            let secret = entry.credential.take().or(choice.credential).or(old_secret);
            if secret.is_none() && index.is_none() {
                return Err(ApiError::Protocol);
            }
            profile.credential_present = secret.is_some();
            let record = Record {
                ciphertext: secret
                    .as_ref()
                    .map(|s| self.cipher.seal(s, &context(&profile)))
                    .transpose()?
                    .unwrap_or_default(),
                profile: profile.clone(),
            };
            if let Some(i) = index {
                candidate.hosts[i] = record;
                result.updated += 1;
            } else {
                candidate.hosts.push(record);
                result.added += 1;
            }
            result.profiles.push(profile);
        }
        if candidate.hosts.len() > MAX_HOSTS {
            return Err(ApiError::Capacity);
        }
        let has_screens = !preview.payload.desktops.is_empty();
        if has_screens {
            let mut desktops = guard.desktops.clone();
            for (mut entry, info) in preview.payload.desktops.into_iter().zip(
                preview
                    .entries
                    .iter()
                    .filter(|e| matches!(e.details, ImportDetails::Screen { .. })),
            ) {
                let Some(choice) = choices.remove(&info.key) else {
                    result.skipped += 1;
                    continue;
                };
                if choice.action == ImportAction::Skip {
                    result.skipped += 1;
                    continue;
                }
                let ImportDetails::Screen { target, .. } = &info.details else {
                    return Err(ApiError::Protocol);
                };
                let (profile, index) = match (choice.action, target) {
                    (ImportAction::Add, None) if info.match_status == MatchStatus::New => (
                        DesktopProfile {
                            id: uuid::Uuid::new_v4().to_string(),
                            revision: 1,
                            name: entry.name,
                            mcp_url: entry.mcp_url,
                            token_present: true,
                        },
                        None,
                    ),
                    (ImportAction::Update, Some(old))
                        if info.match_status == MatchStatus::Duplicate =>
                    {
                        let i = desktops
                            .iter()
                            .position(|r| r.profile == *old)
                            .ok_or(ApiError::StateChanged)?;
                        (
                            DesktopProfile {
                                id: old.id.clone(),
                                revision: old
                                    .revision
                                    .checked_add(1)
                                    .ok_or(ApiError::StateChanged)?,
                                name: entry.name,
                                mcp_url: entry.mcp_url,
                                token_present: true,
                            },
                            Some(i),
                        )
                    }
                    _ => return Err(ApiError::Protocol),
                };
                if choice.credential.is_some() && (index.is_some() || entry.token.is_some()) {
                    return Err(ApiError::Protocol);
                }
                let token = match entry.token.take().or(choice.credential) {
                    Some(token) => token,
                    None => {
                        let i = index.ok_or(ApiError::Protocol)?;
                        self.cipher.unseal(
                            &desktops[i].token_ciphertext,
                            &instance_profiles::desktop_context(&desktops[i].profile),
                        )?
                    }
                };
                if !token.expose().is_ascii() {
                    return Err(ApiError::Protocol);
                }
                let record = instance_profiles::DesktopRecord {
                    token_ciphertext: self
                        .cipher
                        .seal(&token, &instance_profiles::desktop_context(&profile))?,
                    profile: profile.clone(),
                };
                if let Some(i) = index {
                    desktops[i] = record;
                    result.updated += 1;
                } else {
                    desktops.push(record);
                    result.added += 1;
                }
                result.desktops.push(profile);
            }
            if result.added + result.updated > 0 {
                candidate.desktops = desktops;
                // save() writes the one-time pre-desktop backup itself,
                // only after the candidate validated and serialized.
                self.save(&mut guard, candidate)?;
            }
        } else if result.added + result.updated > 0 {
            self.save(&mut guard, candidate)?;
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_selection_wire_contract_is_camel_case_and_strict() {
        // kind defaults to host and ids/revisions are required.
        let s: ExportSelection =
            serde_json::from_str(r#"{"id":"h1","expectedRevision":3}"#).unwrap();
        assert_eq!(s.kind, TransferKind::Host);
        assert_eq!(s.id, "h1");
        assert_eq!(s.expected_revision, 3);
        let s: ExportSelection =
            serde_json::from_str(r#"{"kind":"screen","id":"d1","expectedRevision":9}"#).unwrap();
        assert_eq!(s.kind, TransferKind::Screen);
        for raw in [
            // Unknown fields are denied on the native boundary.
            r#"{"id":"h1","expectedRevision":1,"extra":true}"#,
            r#"{"kind":"host","id":"h1"}"#,
            r#"{"kind":"Host","id":"h1","expectedRevision":1}"#,
            r#"{"kind":"desktop","id":"h1","expectedRevision":1}"#,
            r#"{"id":"h1","expectedRevision":"3"}"#,
        ] {
            assert!(
                serde_json::from_str::<ExportSelection>(raw).is_err(),
                "accepted {raw}"
            );
        }
    }

    #[test]
    fn transfer_kind_and_import_action_use_lowercase_wire_names() {
        for (raw, kind) in [
            (r#""host""#, TransferKind::Host),
            (r#""screen""#, TransferKind::Screen),
        ] {
            assert_eq!(serde_json::from_str::<TransferKind>(raw).unwrap(), kind);
        }
        assert!(serde_json::from_str::<TransferKind>(r#""Host""#).is_err());
        for (raw, action) in [
            (r#""add""#, ImportAction::Add),
            (r#""update""#, ImportAction::Update),
            (r#""skip""#, ImportAction::Skip),
        ] {
            assert_eq!(serde_json::from_str::<ImportAction>(raw).unwrap(), action);
        }
        assert!(serde_json::from_str::<ImportAction>(r#""Add""#).is_err());
    }

    #[test]
    fn match_status_serializes_the_vue_preview_strings() {
        for (status, wire) in [
            (MatchStatus::New, "new"),
            (MatchStatus::Duplicate, "duplicate"),
            (MatchStatus::Ambiguous, "ambiguous"),
        ] {
            assert_eq!(status.as_str(), wire);
            assert_eq!(
                serde_json::to_string(&status).unwrap(),
                format!("\"{wire}\"")
            );
        }
    }

    fn host_entry(has_credential: bool) -> ImportEntry {
        ImportEntry {
            key: "k".into(),
            name: "Desk".into(),
            match_status: MatchStatus::New,
            details: ImportDetails::Host {
                origin: "https://a.example/".into(),
                metadata: ConnectionMetadata::default(),
                has_credential,
                target: None,
            },
        }
    }

    #[test]
    fn import_entry_reports_secret_presence_per_kind() {
        assert!(host_entry(true).has_secret());
        assert!(!host_entry(false).has_secret());
        let screen = ImportEntry {
            key: "k".into(),
            name: "Desk".into(),
            match_status: MatchStatus::New,
            details: ImportDetails::Screen {
                mcp_url: "https://a.example/mcp".into(),
                has_token: true,
                target: None,
            },
        };
        assert!(screen.has_secret());
    }

    #[test]
    fn import_entry_serializes_kind_tag_and_camel_case_fields() {
        let json = serde_json::to_value(host_entry(true)).unwrap();
        assert_eq!(json["kind"], "host");
        assert_eq!(json["matchStatus"], "new");
        assert_eq!(json["hasCredential"], true);
        assert_eq!(json["origin"], "https://a.example/");
        assert!(json.get("has_secret").is_none());
        assert!(json.get("match_status").is_none());
        let json = serde_json::to_value(ImportEntry {
            key: "k".into(),
            name: "Desk".into(),
            match_status: MatchStatus::Duplicate,
            details: ImportDetails::Screen {
                mcp_url: "https://a.example/mcp".into(),
                has_token: false,
                target: None,
            },
        })
        .unwrap();
        assert_eq!(json["kind"], "screen");
        assert_eq!(json["mcpUrl"], "https://a.example/mcp");
        assert_eq!(json["hasToken"], false);
    }
}
