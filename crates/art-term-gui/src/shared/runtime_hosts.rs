//! Native-only runtime Host management. No command returns a credential.

use art_term_core::{
    model::{Category, ConnectionKind, ConnectionMetadata},
    openab::{
        api::{AdminClient, ApiError},
        profiles::{HostProfile, HostStore},
        session::SessionError,
    },
    secret::{Secret, SecretError},
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tauri::State;

pub struct RuntimeHosts {
    pub store: Result<HostStore, ApiError>,
    pub admin: Result<AdminClient, ApiError>,
    #[cfg(all(debug_assertions, feature = "openab-fixture"))]
    pub fixture_ca: Result<Option<Vec<u8>>, ApiError>,
}
impl RuntimeHosts {
    /// Freshness gate run before EVERY attach attempt: a Host removed or
    /// edited while a caller waited (grant renewal, recovery backoff)
    /// must fail `StateChanged` before any connection to the stale
    /// origin. `is_current` also re-checks the on-disk fingerprint.
    fn ensure_attach_current(
        &self,
        profile: &art_term_core::openab::profiles::HostProfile,
    ) -> Result<(), SessionError> {
        if !self
            .store()
            .map_err(SessionError::from)?
            .is_current(profile)
            .map_err(SessionError::from)?
        {
            return Err(SessionError::StateChanged);
        }
        Ok(())
    }
    pub async fn attach(
        &self,
        host: art_term_core::openab::profiles::HostSnapshot,
        grant: art_term_core::openab::api::SessionGrant,
        since: u64,
        generation: u64,
    ) -> Result<
        art_term_core::openab::session::SessionHandle,
        art_term_core::openab::session::SessionError,
    > {
        self.ensure_attach_current(&host.profile)?;
        #[cfg(all(debug_assertions, feature = "openab-fixture"))]
        if let Some(ca) = self
            .fixture_ca
            .as_ref()
            .map_err(|e| art_term_core::openab::session::SessionError::from(*e))?
        {
            return art_term_core::openab::session::SessionHandle::attach_fixture(
                host, grant, since, generation, ca,
            )
            .await;
        }
        art_term_core::openab::session::SessionHandle::attach(host, grant, since, generation).await
    }
    /// Attach by binding + retained token — same-token `?since=` resume
    /// and the dedicated screenshot Shell. No credential snapshot needed:
    /// the token is the only secret this path uses.
    pub async fn attach_token(
        &self,
        binding: art_term_core::openab::session::SessionBinding,
        token: art_term_core::secret::Secret,
        since: u64,
        generation: u64,
    ) -> Result<
        art_term_core::openab::session::SessionHandle,
        art_term_core::openab::session::SessionError,
    > {
        self.ensure_attach_current(&binding.profile)?;
        #[cfg(all(debug_assertions, feature = "openab-fixture"))]
        if let Some(ca) = self
            .fixture_ca
            .as_ref()
            .map_err(|e| art_term_core::openab::session::SessionError::from(*e))?
        {
            return art_term_core::openab::session::SessionHandle::attach_token_fixture(
                binding, token, since, generation, ca,
            )
            .await;
        }
        art_term_core::openab::session::SessionHandle::attach_token(
            binding, token, since, generation,
        )
        .await
    }
    pub(crate) fn store(&self) -> Result<&HostStore, ApiError> {
        self.store.as_ref().map_err(|error| *error)
    }
    pub(crate) fn admin(&self) -> Result<AdminClient, ApiError> {
        self.admin.as_ref().cloned().map_err(|error| *error)
    }
}

/// Deliberately no Debug/Serialize: this is a one-shot native input only.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostInput {
    id: Option<String>,
    expected_revision: Option<u64>,
    name: String,
    base_url: String,
    credential: String,
    metadata: Option<ConnectionMetadata>,
    category: Option<Category>,
    display_name: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostTest {
    session_count: usize,
    draining: bool,
    teardown_best_effort: bool,
    continuity_verified: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostError {
    kind: ApiError,
    message: &'static str,
}
impl From<SecretError> for HostError {
    fn from(kind: SecretError) -> Self {
        Self::from(ApiError::from(kind))
    }
}
impl From<ApiError> for HostError {
    fn from(kind: ApiError) -> Self {
        let message = match kind {
            ApiError::Auth => "主機認證被拒絕，請更新認證。",
            ApiError::Tls => "HTTPS 憑證驗證失敗，請確認網址與主機憑證。",
            ApiError::Transport => "無法連到主機，請確認網路與服務。",
            ApiError::Timeout => "主機回應逾時。",
            ApiError::GatewayUnavailable => {
                "主機入口暫時無法連到服務，請檢查主機服務與轉送設定後重試。"
            }
            ApiError::Throttled => "主機暫時限制請求，請稍後重試。",
            ApiError::Capacity => "主機或本機資料已達容量限制。",
            ApiError::SessionMissing => "遠端 Shell 已不存在。",
            ApiError::SessionDead => "遠端 Shell 已結束。",
            ApiError::UpgradeRequired => "主機 runtime 需要升級，才能使用此版本的 Shell 連線。",
            ApiError::Replacement => {
                "遠端 runtime 或 Shell 已更換，請重新選擇，原連線不會自動改綁。"
            }
            ApiError::Protocol => "資料格式不符；請使用完整 HTTPS 主機網址與有效認證。",
            ApiError::StateChanged => "主機資料已變更，請重新整理。",
            ApiError::Storage => "無法讀寫受保護的主機認證，原資料已保留。",
        };
        Self { kind, message }
    }
}
type Reply<T> = Result<T, HostError>;

#[cfg(all(debug_assertions, feature = "openab-fixture"))]
pub fn load_fixture_ca() -> Result<Option<Vec<u8>>, ApiError> {
    let Some(value) = std::env::var_os("ART_TERM_OPENAB_FIXTURE_CA") else {
        return Ok(None);
    };
    let path = std::path::PathBuf::from(value);
    let metadata = std::fs::symlink_metadata(&path).map_err(|_| ApiError::Storage)?;
    if !path.is_absolute()
        || !metadata.is_file()
        || metadata.file_type().is_symlink()
        || metadata.len() > 65536
    {
        return Err(ApiError::Storage);
    }
    Ok(Some(std::fs::read(path).map_err(|_| ApiError::Storage)?))
}

/// Safe saved-profile DTO. Persisted metadata is the only capability
/// source — the retired runtime catalog has no fallback. No credential
/// is returned.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeHostDto {
    #[serde(flatten)]
    profile: HostProfile,
    #[serde(skip_serializing_if = "Option::is_none")]
    category: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent_tool: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    display_name: Option<String>,
}
impl RuntimeHostDto {
    fn resolved(profile: HostProfile) -> Self {
        let metadata = profile.metadata.clone().unwrap_or_default();
        Self {
            category: Some(if metadata.category == Category::Agent {
                "agent"
            } else {
                "host"
            }),
            agent_tool: metadata
                .display_name
                .clone()
                .filter(|name| !name.trim().is_empty())
                .or_else(|| metadata.coding_cli.as_ref().map(|c| c.name.clone())),
            display_name: metadata.display_name.clone(),
            profile,
        }
    }
}

#[tauri::command]
pub async fn gui_runtime_hosts(state: State<'_, Arc<RuntimeHosts>>) -> Reply<Vec<RuntimeHostDto>> {
    let hosts = state.inner().clone();
    tokio::task::spawn_blocking(move || -> Result<Vec<RuntimeHostDto>, ApiError> {
        Ok(hosts
            .store()?
            .list()?
            .into_iter()
            .map(|profile| RuntimeHostDto::resolved(profile))
            .collect())
    })
    .await
    .map_err(|_| HostError::from(ApiError::StateChanged))?
    .map_err(Into::into)
}

#[tauri::command]
pub async fn gui_runtime_save_host(
    state: State<'_, Arc<RuntimeHosts>>,
    mut input: HostInput,
) -> Reply<RuntimeHostDto> {
    // Transfer the one-shot secret before validation, so every failure path
    // after deserialization drops a zeroizing Secret rather than a raw String.
    let value = std::mem::take(&mut input.credential);
    let credential = if value.is_empty() {
        None
    } else {
        Some(Secret::new(value).map_err(HostError::from)?)
    };
    let hosts = state.inner().clone();
    tokio::task::spawn_blocking(move || -> Result<RuntimeHostDto, ApiError> {
        if input.category.is_some() && input.metadata.is_some() {
            return Err(ApiError::Protocol);
        }
        if let Some(category) = input.category {
            let profile = match (&input.id, input.expected_revision) {
                (Some(id), Some(revision)) => {
                    let p = hosts
                        .store()?
                        .list()?
                        .into_iter()
                        .find(|p| &p.id == id)
                        .ok_or(ApiError::StateChanged)?;
                    if p.revision != revision {
                        return Err(ApiError::StateChanged);
                    }
                    Some(p)
                }
                (None, None) => None,
                _ => return Err(ApiError::StateChanged),
            };
            input.metadata = Some(category_metadata(
                category,
                profile.as_ref(),
                &input.base_url,
            )?);
        }
        if let Some(name) = input.display_name {
            let mut metadata = match input.metadata.take() {
                Some(metadata) => metadata,
                None => {
                    let existing = match &input.id {
                        Some(id) => hosts
                            .store()?
                            .list()?
                            .into_iter()
                            .find(|p| &p.id == id)
                            .and_then(|p| p.metadata),
                        None => None,
                    };
                    existing.unwrap_or_default()
                }
            };
            if name.chars().any(char::is_control) {
                return Err(ApiError::Protocol);
            }
            metadata.display_name = Some(name.trim().to_owned()).filter(|v| !v.is_empty());
            metadata
                .normalize_and_validate()
                .map_err(|_| ApiError::Protocol)?;
            input.metadata = Some(metadata);
        }
        let profile = match (input.id, input.expected_revision) {
            (Some(id), Some(revision)) => hosts.store()?.update(
                &id,
                revision,
                input.name,
                input.base_url,
                credential,
                input.metadata,
            )?,
            (None, None) => hosts.store()?.add(
                input.name,
                input.base_url,
                credential.ok_or(ApiError::Protocol)?,
                input.metadata,
            )?,
            _ => return Err(ApiError::StateChanged),
        };
        Ok(RuntimeHostDto::resolved(profile))
    })
    .await
    .map_err(|_| HostError::from(ApiError::StateChanged))?
    .map_err(Into::into)
}

fn category_metadata(
    category: Category,
    existing: Option<&HostProfile>,
    origin: &str,
) -> Result<ConnectionMetadata, ApiError> {
    art_term_core::model::canonical_origin(origin)?;
    let mut metadata = existing
        .and_then(|p| p.metadata.clone())
        .unwrap_or_default();
    metadata.category = category;
    Ok(metadata)
}

#[tauri::command]
pub async fn gui_runtime_reorder_connections(
    state: State<'_, Arc<RuntimeHosts>>,
    kind: ConnectionKind,
    expected_ids: Vec<String>,
    ordered_ids: Vec<String>,
) -> Reply<()> {
    let hosts = state.inner().clone();
    tokio::task::spawn_blocking(move || {
        hosts
            .store()?
            .reorder_connections(kind, &expected_ids, &ordered_ids)
    })
    .await
    .map_err(|_| HostError::from(ApiError::StateChanged))?
    .map_err(Into::into)
}

#[tauri::command]
pub async fn gui_runtime_delete_host(
    state: State<'_, Arc<RuntimeHosts>>,
    id: String,
    expected_revision: u64,
) -> Reply<()> {
    let hosts = state.inner().clone();
    tokio::task::spawn_blocking(move || hosts.store()?.delete(&id, expected_revision))
        .await
        .map_err(|_| HostError::from(ApiError::StateChanged))?
        .map_err(Into::into)
}

#[tauri::command]
pub async fn gui_runtime_test_host(
    state: State<'_, Arc<RuntimeHosts>>,
    id: String,
    expected_revision: u64,
) -> Reply<HostTest> {
    let hosts = state.inner().clone();
    let snapshot = hosts
        .store()
        .map_err(HostError::from)?
        .snapshot(&id)
        .map_err(HostError::from)?;
    if snapshot.profile.revision != expected_revision {
        return Err(ApiError::StateChanged.into());
    }
    let list = hosts
        .admin()
        .map_err(HostError::from)?
        .list(&snapshot)
        .await
        .map_err(HostError::from)?;
    if !hosts
        .store()
        .map_err(HostError::from)?
        .is_current(&snapshot.profile)
        .map_err(HostError::from)?
    {
        return Err(ApiError::StateChanged.into());
    }
    Ok(HostTest {
        session_count: list.sessions.len(),
        draining: list.draining,
        // Empty/unidentified runtime must not be represented as guaranteed.
        teardown_best_effort: list.sessions.is_empty()
            || list.sessions.iter().any(|s| s.teardown_best_effort),
        // Verified continuation needs the reviewed patched runtime and session
        // state machine; successful admin authentication alone is insufficient.
        continuity_verified: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_failure_serializes_a_fixed_local_message() {
        let value = serde_json::to_value(HostError::from(ApiError::GatewayUnavailable)).unwrap();
        assert_eq!(value["kind"], "gatewayUnavailable");
        assert_eq!(
            value["message"],
            "主機入口暫時無法連到服務，請檢查主機服務與轉送設定後重試。"
        );
    }
    #[test]
    fn category_update_preserves_local_metadata_without_catalog() {
        use art_term_core::model::{Category, CodingCli, ConnectionMetadata, DesktopTransport};
        let capabilities = ConnectionMetadata {
            display_name: None,
            category: Category::Agent,
            desktop_transport: Some(DesktopTransport::RuntimeMcp),
            coding_cli: Some(CodingCli {
                id: "assistant".into(),
                name: "Assistant".into(),
                command: "assistant-cli".into(),
                args: vec![],
            }),
        };
        let mut profile = HostProfile {
            id: "fixture".into(),
            revision: 7,
            name: "Fixture".into(),
            base_url: "https://fixture.test/".into(),
            credential_present: true,
            metadata: None,
        };
        // No persisted metadata and no catalog: capabilities stay default.
        for existing in [None, Some(&profile)] {
            let changed =
                category_metadata(Category::Host, existing, "https://fixture.test:443/").unwrap();
            assert_eq!(changed.category, Category::Host);
            assert!(changed.desktop_transport.is_none());
            assert!(changed.coding_cli.is_none());
        }
        profile.metadata = Some(capabilities.clone());
        // Persisted metadata wins over the requested category flip and
        // survives an origin change — only `category` is overridden.
        let local =
            category_metadata(Category::Host, Some(&profile), "https://other.test").unwrap();
        assert_eq!(local.category, Category::Host);
        assert_eq!(local.desktop_transport, capabilities.desktop_transport);
        assert_eq!(local.coding_cli, capabilities.coding_cli);
        let agent =
            category_metadata(Category::Agent, Some(&profile), "https://other.test").unwrap();
        assert_eq!(agent.category, Category::Agent);
        assert_eq!(agent.desktop_transport, capabilities.desktop_transport);
        assert!(category_metadata(Category::Host, None, "not-a-url").is_err());
        let input: HostInput = serde_json::from_value(serde_json::json!({ "name":"Fixture", "baseUrl":"https://fixture.test", "credential":"fixture", "category":"agent" })).unwrap();
        assert_eq!(input.category, Some(Category::Agent));
    }
    #[test]
    fn metadata_ipc_and_dto_work_without_catalog_or_private_build() {
        let input: HostInput = serde_json::from_value(serde_json::json!({
            "name": "Local name", "baseUrl": "https://local.test/", "credential": "fixture",
            "metadata": {"category":"agent", "desktop_transport":"runtime-mcp", "coding_cli": {"id":"assistant", "name":"Assistant", "command":"assistant-cli", "args":["--model", "custom"]}}
        })).unwrap();
        let profile = HostProfile {
            id: uuid::Uuid::new_v4().to_string(),
            revision: 7,
            name: input.name,
            base_url: input.base_url,
            credential_present: true,
            metadata: input.metadata,
        };
        assert!(profile.metadata.as_ref().unwrap().has_runtime_mcp());
        let dto = serde_json::to_value(RuntimeHostDto::resolved(profile.clone())).unwrap();
        assert_eq!(dto["category"], "agent");
        assert_eq!(dto["name"], "Local name");
        assert_eq!(dto["revision"], 7);
        assert!(dto.get("credential").is_none());
        assert!(serde_json::to_value(dto)
            .unwrap()
            .get("codingCli")
            .is_none());
    }

    /// Issue #57 review: every attach attempt revalidates the catalog.
    /// A Host deleted during recovery backoff must stop the retry loop
    /// with `StateChanged` BEFORE any connection to the stale origin —
    /// `StateChanged` is terminal in `Recovery::resume`, so exactly two
    /// attempts run and the second never reaches the network.
    #[tokio::test]
    async fn attach_token_stops_recovery_before_stale_origin_connect() {
        use art_term_core::{
            openab::session::{Recovery, SessionBinding},
            secret::{CredentialCipher, CredentialContext},
        };
        struct Cipher;
        impl CredentialCipher for Cipher {
            fn seal(&self, _: &Secret, _: &CredentialContext) -> Result<Vec<u8>, SecretError> {
                Ok(vec![1])
            }
            fn unseal(&self, _: &[u8], _: &CredentialContext) -> Result<Secret, SecretError> {
                Secret::new("fictional".into())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        // A retained loopback listener counts real TCP accepts: attempt
        // 1 connects then fails its TLS handshake when the socket is
        // dropped (Transport — retried); if the freshness gate were
        // missing, the stale attempt would connect too and the count
        // would reach 2.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        {
            let accepted = accepted.clone();
            std::thread::spawn(move || {
                while let Ok((stream, _)) = listener.accept() {
                    accepted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    drop(stream);
                }
            });
        }
        let store = HostStore::load(dir.path().join("connections.toml"), Arc::new(Cipher)).unwrap();
        let profile = store
            .add(
                "Fixture".into(),
                format!("https://127.0.0.1:{port}/"),
                Secret::new("fictional".into()).unwrap(),
                None,
            )
            .unwrap();
        let hosts = RuntimeHosts {
            store: Ok(store),
            admin: Err(ApiError::Storage),
            #[cfg(all(debug_assertions, feature = "openab-fixture"))]
            fixture_ca: Ok(None),
        };
        let recovery = Recovery::default();
        let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let mut attempts = 0u32;
        let result = recovery
            .resume(cancel_rx, || {
                attempts += 1;
                let attempt = attempts;
                let binding = SessionBinding {
                    profile: profile.clone(),
                    name: "fixture-shell".into(),
                    generation: 1,
                };
                let token = Secret::new("fixture-token".into()).unwrap();
                let hosts = &hosts;
                let profile = profile.clone();
                async move {
                    if attempt == 2 {
                        // Another writer removes the Host while the first
                        // transport failure sits in retry backoff.
                        hosts
                            .store()
                            .unwrap()
                            .delete(&profile.id, profile.revision)
                            .unwrap();
                    }
                    hosts.attach_token(binding, token, 0, attempt as u64).await
                }
            })
            .await;
        assert!(matches!(result, Err(SessionError::StateChanged)));
        assert_eq!(attempts, 2, "stale catalog must stop the retry loop");
        assert_eq!(
            accepted.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "only the pre-mutation attempt may reach the network"
        );
    }
}
