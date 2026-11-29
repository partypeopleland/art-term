//! Standalone encrypted desktop catalog. Schema-6 `[[desktops]]` records
//! decode into a strict DTO at load — unknown fields, non-canonical UUIDs
//! and unauthenticatable tokens fail fast — and are re-encoded canonically
//! on every save together with the Host connections.
use super::{fingerprint, read_source, HostStore};
use crate::openab::api::ApiError;
use crate::{
    model::{is_canonical_uuid, validate_profile_name, DesktopProfile, DesktopSnapshot},
    secret::{CredentialContext, Secret},
};
use serde::{Deserialize, Serialize};
use std::{fs, io::Write};

/// Private disk DTO for one schema-6 `desktops` entry. Writes use the
/// canonical snake_case `mcp_url`; schema-6 files written by earlier
/// builds used camelCase `mcpUrl` / `tokenPresent`, which stay readable
/// through serde aliases without leaking into new writes.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DiskDesktop {
    pub id: String,
    pub revision: u64,
    pub name: String,
    #[serde(rename = "mcp_url", alias = "mcpUrl")]
    pub mcp_url: String,
    /// Read-only carrier for the schema-6 camelCase `tokenPresent`;
    /// a stored desktop always has a sealed token, so `false` is
    /// rejected. The snake_case `token_present` key is not part of the
    /// disk contract and fails `deny_unknown_fields`.
    #[serde(rename = "tokenPresent", default, skip_serializing)]
    pub legacy_token_present: Option<bool>,
    pub token_ciphertext: Vec<u8>,
}
impl DiskDesktop {
    pub(super) fn into_record(self) -> Result<DesktopRecord, ApiError> {
        if self.legacy_token_present == Some(false) {
            return Err(ApiError::Protocol);
        }
        Ok(DesktopRecord {
            profile: DesktopProfile {
                id: self.id,
                revision: self.revision,
                name: self.name,
                mcp_url: self.mcp_url,
                token_present: self.legacy_token_present.unwrap_or(true),
            },
            token_ciphertext: self.token_ciphertext,
        })
    }
    pub(super) fn from_record(record: &DesktopRecord) -> Self {
        Self {
            id: record.profile.id.clone(),
            revision: record.profile.revision,
            name: record.profile.name.clone(),
            mcp_url: record.profile.mcp_url.clone(),
            legacy_token_present: None,
            token_ciphertext: record.token_ciphertext.clone(),
        }
    }
}
#[derive(Clone)]
pub(super) struct DesktopRecord {
    pub(super) profile: DesktopProfile,
    pub(super) token_ciphertext: Vec<u8>,
}
pub(super) fn desktop_context(profile: &DesktopProfile) -> CredentialContext {
    CredentialContext {
        schema: 2,
        host_id: format!("instance-mcp:{}", profile.id),
        origin: profile.mcp_url.clone(),
        revision: profile.revision,
    }
}
pub(super) fn validate(items: &[DesktopRecord]) -> Result<(), ApiError> {
    if items.len() > 64 {
        return Err(ApiError::Capacity);
    }
    let mut ids = std::collections::HashSet::new();
    for item in items {
        let p = &item.profile;
        validate_profile_name(&p.name).map_err(|_| ApiError::Protocol)?;
        // Desktop ids are credential-AAD material: only the canonical
        // lowercase UUID spelling loads, so hand-edited uppercase ids
        // fail fast at startup instead of at first Screen use.
        if !is_canonical_uuid(&p.id)
            || !ids.insert(&p.id)
            || p.revision == 0
            || !p.token_present
            || item.token_ciphertext.is_empty()
            || item.token_ciphertext.len() > 32768
            || crate::model::canonical_mcp_url(&p.mcp_url).map_err(|_| ApiError::Protocol)?
                != p.mcp_url
        {
            return Err(ApiError::Protocol);
        }
    }
    Ok(())
}
impl HostStore {
    pub fn desktops(&self) -> Result<Vec<DesktopProfile>, ApiError> {
        let state = self.state.lock().map_err(|_| ApiError::StateChanged)?;
        self.ensure_source(&state)?;
        Ok(state
            .desktops
            .iter()
            .map(|item| item.profile.clone())
            .collect())
    }
    pub fn desktop(&self, id: &str) -> Result<DesktopSnapshot, ApiError> {
        let state = self.state.lock().map_err(|_| ApiError::StateChanged)?;
        self.ensure_source(&state)?;
        let item = state
            .desktops
            .iter()
            .find(|item| item.profile.id == id)
            .ok_or(ApiError::StateChanged)?;
        let token = self
            .cipher
            .unseal(&item.token_ciphertext, &desktop_context(&item.profile))?;
        if !token.expose().is_ascii() {
            return Err(ApiError::Protocol);
        }
        Ok(DesktopSnapshot {
            profile: item.profile.clone(),
            token,
        })
    }
    pub fn save_desktop(
        &self,
        id: Option<&str>,
        expected_revision: Option<u64>,
        name: String,
        url: String,
        token: Option<Secret>,
    ) -> Result<DesktopProfile, ApiError> {
        validate_profile_name(&name).map_err(|_| ApiError::Protocol)?;
        let url = crate::model::canonical_mcp_url(&url).map_err(|_| ApiError::Protocol)?;
        let mut guard = self.state.lock().map_err(|_| ApiError::StateChanged)?;
        self.ensure_source(&guard)?;
        let mut desktops = guard.desktops.clone();
        let index = match (id, expected_revision) {
            (None, None) => None,
            (Some(id), Some(revision)) => Some(
                desktops
                    .iter()
                    .position(|d| d.profile.id == id && d.profile.revision == revision)
                    .ok_or(ApiError::StateChanged)?,
            ),
            _ => return Err(ApiError::StateChanged),
        };
        let secret = match (token, index) {
            (Some(token), _) => token,
            (None, Some(i)) if desktops[i].profile.mcp_url == url => self.cipher.unseal(
                &desktops[i].token_ciphertext,
                &desktop_context(&desktops[i].profile),
            )?,
            _ => return Err(ApiError::Protocol),
        };
        if !secret.expose().is_ascii() {
            return Err(ApiError::Protocol);
        }
        let profile = DesktopProfile {
            id: index
                .map(|i| desktops[i].profile.id.clone())
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            revision: index
                .map(|i| {
                    desktops[i]
                        .profile
                        .revision
                        .checked_add(1)
                        .ok_or(ApiError::StateChanged)
                })
                .transpose()?
                .unwrap_or(1),
            name,
            mcp_url: url,
            token_present: true,
        };
        let item = DesktopRecord {
            token_ciphertext: self.cipher.seal(&secret, &desktop_context(&profile))?,
            profile: profile.clone(),
        };
        if let Some(i) = index {
            desktops[i] = item;
        } else {
            desktops.push(item);
        }
        let mut candidate = guard.clone();
        candidate.desktops = desktops;
        self.save(&mut guard, candidate)?;
        Ok(profile)
    }
    pub fn delete_desktop(&self, id: &str, expected_revision: u64) -> Result<(), ApiError> {
        let mut guard = self.state.lock().map_err(|_| ApiError::StateChanged)?;
        self.ensure_source(&guard)?;
        let mut desktops = guard.desktops.clone();
        let index = desktops
            .iter()
            .position(|item| item.profile.id == id && item.profile.revision == expected_revision)
            .ok_or(ApiError::StateChanged)?;
        desktops.remove(index);
        let mut candidate = guard.clone();
        candidate.desktops = desktops;
        self.save(&mut guard, candidate)
    }
    /// One-time snapshot of the pre-desktop catalog, invoked from `save`
    /// only after the candidate validated and serialized. `expected` is
    /// the fingerprint `ensure_source` already verified, so a concurrent
    /// external edit aborts before the backup is written. First writer
    /// wins: an existing backup is never overwritten, republished, or
    /// deleted — after validation it stays untouched even when it holds
    /// older bytes than the current catalog. The snapshot is the flat
    /// sibling `<stem>.pre-desktops<.ext>` derived from the catalog's
    /// canonical identity — the released `connections.pre-desktops.toml`
    /// contract for the default catalog. Returns whether THIS call
    /// created the file, so `save` can roll it back when the catalog
    /// persist fails — the backup may only exist for a catalog that
    /// actually migrated.
    pub(super) fn backup_before_desktops(
        &self,
        expected: &Option<Vec<u8>>,
    ) -> Result<bool, ApiError> {
        let Some(bytes) = read_source(&self.path)? else {
            return Ok(false);
        };
        if fingerprint(Some(&bytes)) != *expected {
            return Err(ApiError::StateChanged);
        }
        let backup = super::backup_path(&self.path);
        match fs::symlink_metadata(&backup) {
            Ok(_) => {
                // An existing snapshot is only acceptable as a plain
                // private file; anything else is left untouched and
                // rejected. Valid or not, its bytes are never changed.
                validate_backup_file(&backup)?;
                Ok(false)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let temp = self.stage_backup(&bytes)?;
                match temp.persist_noclobber(&backup) {
                    Ok(_) => Ok(true),
                    // A non-cooperating writer published first; first
                    // writer wins — keep its file if it is a valid
                    // private backup, regardless of its content.
                    Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                        validate_backup_file(&backup)?;
                        Ok(false)
                    }
                    Err(_) => Err(ApiError::Storage),
                }
            }
            Err(_) => Err(ApiError::Storage),
        }
    }
    /// Stage the pre-desktop snapshot in a temp file inside the
    /// catalog's real parent directory (write + fsync, owner-only
    /// perms); publishing is the caller's `persist_noclobber` onto the
    /// flat backup path, which requires the temp file to share the
    /// destination filesystem.
    fn stage_backup(&self, bytes: &[u8]) -> Result<tempfile::NamedTempFile, ApiError> {
        let backup = super::backup_path(&self.path);
        let parent = backup.parent().unwrap_or_else(|| std::path::Path::new("."));
        let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|_| ApiError::Storage)?;
        temp.write_all(bytes).map_err(|_| ApiError::Storage)?;
        temp.as_file().sync_all().map_err(|_| ApiError::Storage)?;
        Ok(temp)
    }
}
/// An existing backup must be a regular, non-symlink file with
/// owner-only permissions (umask may strip owner bits, so e.g. 0400 is
/// acceptable; group/other access is not) before it is trusted. Only a
/// single `symlink_metadata` lstat is used — no read — so the check is
/// atomic with respect to path swaps.
fn validate_backup_file(path: &std::path::Path) -> Result<(), ApiError> {
    let metadata = fs::symlink_metadata(path).map_err(|_| ApiError::Storage)?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(ApiError::Storage);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // FILE_ATTRIBUTE_REPARSE_POINT: symlink_metadata does not follow
        // the final component, so ANY reparse point — including
        // non-directory, non-symlink ones — is rejected outright.
        if metadata.file_attributes() & 0x400 != 0 {
            return Err(ApiError::Storage);
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(ApiError::Storage);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "3f6b1c2e-8a4d-4e5f-9b7c-0d1e2f3a4b5c";

    #[test]
    fn disk_desktop_reads_schema6_camel_case_and_rejects_false_token() {
        // A schema-6 file written by an earlier build used camelCase keys.
        let legacy: DiskDesktop = toml::from_str(&format!(
            "id = \"{ID}\"\nrevision = 3\nname = \"Desk\"\nmcpUrl = \"https://desk.example/mcp\"\ntokenPresent = true\ntoken_ciphertext = [1, 2, 3]"
        ))
        .unwrap();
        let record = legacy.into_record().unwrap();
        assert_eq!(record.profile.mcp_url, "https://desk.example/mcp");
        assert!(record.profile.token_present);

        // Legacy camelCase `tokenPresent = false` stays rejected.
        let disk: DiskDesktop = toml::from_str(&format!(
            "id = \"{ID}\"\nrevision = 1\nname = \"D\"\nmcpUrl = \"https://d.example/mcp\"\ntokenPresent = false\ntoken_ciphertext = [1]"
        ))
        .unwrap();
        assert!(disk.into_record().is_err());

        // snake_case `token_present` was never a disk field — the strict
        // DTO rejects it whether true or false.
        for value in ["true", "false"] {
            let source = format!(
                "id = \"{ID}\"\nrevision = 1\nname = \"D\"\nmcp_url = \"https://d.example/mcp\"\ntoken_present = {value}\ntoken_ciphertext = [1]"
            );
            assert!(toml::from_str::<DiskDesktop>(&source).is_err());
        }
    }

    #[test]
    fn disk_desktop_writes_canonical_snake_case_without_token_flags() {
        let record = DesktopRecord {
            profile: DesktopProfile {
                id: ID.into(),
                revision: 2,
                name: "Desk".into(),
                mcp_url: "https://desk.example/mcp".into(),
                token_present: true,
            },
            token_ciphertext: vec![9],
        };
        let value = toml::Value::try_from(DiskDesktop::from_record(&record)).unwrap();
        let table = value.as_table().unwrap();
        assert!(table.contains_key("mcp_url"));
        assert!(!table.contains_key("mcpUrl"));
        assert!(!table.contains_key("token_present"));
        assert!(!table.contains_key("tokenPresent"));
        // Round-trip through the written form stays valid.
        let disk: DiskDesktop = toml::Value::try_into(value).unwrap();
        assert!(disk.into_record().is_ok());
    }
}
