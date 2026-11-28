//! Standalone encrypted desktop catalog. Host-only operations keep the opaque
//! desktop extension byte-for-value, including data from a newer app version.
use super::{
    check_path, encode, read_source, validate_records, Document, HostStore, Record,
    DOC_SCHEMA_DESKTOPS, DOC_SCHEMA_HOSTS, MAX_FILE,
};
use crate::openab::api::ApiError;
use crate::{
    model::{validate_profile_name, DesktopProfile, DesktopSnapshot},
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
    fn into_record(self) -> Result<DesktopRecord, ApiError> {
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
    fn from_record(record: &DesktopRecord) -> Self {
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
fn validate(items: &[DesktopRecord]) -> Result<(), ApiError> {
    if items.len() > 64 {
        return Err(ApiError::Capacity);
    }
    let mut ids = std::collections::HashSet::new();
    for item in items {
        let p = &item.profile;
        validate_profile_name(&p.name).map_err(|_| ApiError::Protocol)?;
        // Parse-only UUID check — non-canonical spellings (e.g. uppercase)
        // are part of the credential AAD and stay readable; strict
        // canonical enforcement is scheduled for a later phase.
        if uuid::Uuid::parse_str(&p.id).is_err()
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
    pub(super) fn desktop_records(&self) -> Result<Vec<DesktopRecord>, ApiError> {
        self.ensure_source()?;
        let Some(bytes) = read_source(&self.path)? else {
            return Ok(Vec::new());
        };
        let value: toml::Value =
            toml::from_str(std::str::from_utf8(&bytes).map_err(|_| ApiError::Protocol)?)
                .map_err(|_| ApiError::Protocol)?;
        let Some(raw) = value.get("desktops") else {
            return Ok(Vec::new());
        };
        if value
            .get("schema_version")
            .and_then(toml::Value::as_integer)
            != Some(i64::from(DOC_SCHEMA_DESKTOPS))
        {
            return Err(ApiError::Protocol);
        }
        let disks: Vec<DiskDesktop> = raw.clone().try_into().map_err(|_| ApiError::Protocol)?;
        let records = disks
            .into_iter()
            .map(DiskDesktop::into_record)
            .collect::<Result<Vec<_>, _>>()?;
        validate(&records)?;
        Ok(records)
    }
    pub fn desktops(&self) -> Result<Vec<DesktopProfile>, ApiError> {
        let _guard = self.records.lock().map_err(|_| ApiError::StateChanged)?;
        Ok(self
            .desktop_records()?
            .into_iter()
            .map(|item| item.profile)
            .collect())
    }
    pub fn desktop(&self, id: &str) -> Result<DesktopSnapshot, ApiError> {
        let _guard = self.records.lock().map_err(|_| ApiError::StateChanged)?;
        let item = self
            .desktop_records()?
            .into_iter()
            .find(|item| item.profile.id == id)
            .ok_or(ApiError::StateChanged)?;
        let token = self
            .cipher
            .unseal(&item.token_ciphertext, &desktop_context(&item.profile))?;
        if !token.expose().is_ascii() {
            return Err(ApiError::Protocol);
        }
        Ok(DesktopSnapshot {
            profile: item.profile,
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
        let records = self.records.lock().map_err(|_| ApiError::StateChanged)?;
        let mut desktops = self.desktop_records()?;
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
        if desktops.is_empty() {
            self.backup_before_desktops()?;
        }
        if let Some(i) = index {
            desktops[i] = item;
        } else {
            desktops.push(item);
        }
        self.save_desktop_records(&records, &desktops)?;
        Ok(profile)
    }
    pub fn delete_desktop(&self, id: &str, expected_revision: u64) -> Result<(), ApiError> {
        let records = self.records.lock().map_err(|_| ApiError::StateChanged)?;
        let mut desktops = self.desktop_records()?;
        let index = desktops
            .iter()
            .position(|item| item.profile.id == id && item.profile.revision == expected_revision)
            .ok_or(ApiError::StateChanged)?;
        desktops.remove(index);
        self.save_desktop_records(&records, &desktops)
    }
    pub(super) fn save_desktop_records(
        &self,
        records: &[Record],
        desktops: &[DesktopRecord],
    ) -> Result<(), ApiError> {
        let bytes = self.encode_desktop_records(records, desktops)?;
        self.persist_bytes(&bytes)
    }
    pub(super) fn encode_desktop_records(
        &self,
        records: &[Record],
        desktops: &[DesktopRecord],
    ) -> Result<Vec<u8>, ApiError> {
        check_path(&self.path)?;
        self.ensure_source()?;
        validate_records(records)?;
        validate(desktops)?;
        let source = read_source(&self.path)?;
        let mut document: Document = toml::from_str(
            std::str::from_utf8(&encode(records, source.as_deref())?)
                .map_err(|_| ApiError::Protocol)?,
        )
        .map_err(|_| ApiError::Protocol)?;
        document.schema_version = if desktops.is_empty() {
            DOC_SCHEMA_HOSTS
        } else {
            DOC_SCHEMA_DESKTOPS
        };
        document.desktops = if desktops.is_empty() {
            None
        } else {
            Some(
                desktops
                    .iter()
                    .map(|record| {
                        toml::Value::try_from(DiskDesktop::from_record(record))
                            .map_err(|_| ApiError::Protocol)
                    })
                    .collect::<Result<_, _>>()?,
            )
        };
        let bytes = toml::to_string(&document)
            .map_err(|_| ApiError::Protocol)?
            .into_bytes();
        if bytes.len() as u64 > MAX_FILE {
            return Err(ApiError::Capacity);
        }
        Ok(bytes)
    }
    pub(super) fn backup_before_desktops(&self) -> Result<(), ApiError> {
        let Some(bytes) = read_source(&self.path)? else {
            return Ok(());
        };
        let backup = self.path.with_file_name("connections.pre-desktops.toml");
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&backup) {
            Ok(mut file) => {
                file.write_all(&bytes).map_err(|_| ApiError::Storage)?;
                file.sync_all().map_err(|_| ApiError::Storage)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let metadata = fs::symlink_metadata(backup).map_err(|_| ApiError::Storage)?;
                if !metadata.is_file() || metadata.file_type().is_symlink() {
                    return Err(ApiError::Storage);
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if metadata.permissions().mode() & 0o077 != 0 {
                        return Err(ApiError::Storage);
                    }
                }
            }
            Err(_) => return Err(ApiError::Storage),
        }
        Ok(())
    }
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
