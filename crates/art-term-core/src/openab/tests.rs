use super::{
    api::{AdminClient, ApiError},
    profiles::HostStore,
};
use crate::{
    model::canonical_origin,
    secret::{CredentialCipher, CredentialContext, Secret, SecretError},
};
use sha2::{Digest, Sha256};
use std::sync::Arc;

/// Deliberately test-only reversible cipher, never compiled into production.
struct FixtureCipher;
impl CredentialCipher for FixtureCipher {
    fn seal(&self, secret: &Secret, ctx: &CredentialContext) -> Result<Vec<u8>, SecretError> {
        let mut tag = Sha256::new();
        tag.update(ctx.authenticated_bytes());
        tag.update(secret.expose());
        let mut bytes = tag.finalize().to_vec();
        bytes.extend(secret.expose().bytes().map(|b| b ^ 0xa5));
        Ok(bytes)
    }
    fn unseal(&self, bytes: &[u8], ctx: &CredentialContext) -> Result<Secret, SecretError> {
        if bytes.len() < 32 {
            return Err(SecretError::Storage);
        }
        let secret = Secret::new(
            String::from_utf8(bytes[32..].iter().map(|b| b ^ 0xa5).collect())
                .map_err(|_| SecretError::Storage)?,
        )?;
        if self.seal(&secret, ctx)? != bytes {
            return Err(SecretError::Storage);
        }
        Ok(secret)
    }
}
/// Test-only cipher whose sealed output is large enough to push an
/// otherwise valid catalog over the on-disk size bound.
struct OversizeCipher;
impl CredentialCipher for OversizeCipher {
    fn seal(&self, _secret: &Secret, _ctx: &CredentialContext) -> Result<Vec<u8>, SecretError> {
        Ok(vec![0x5a; 9000])
    }
    fn unseal(&self, _bytes: &[u8], _ctx: &CredentialContext) -> Result<Secret, SecretError> {
        Err(SecretError::Storage)
    }
}
fn secret() -> Secret {
    Secret::new("fixture-operator-credential".into()).unwrap()
}
#[test]
fn hostile_origins_and_redaction() {
    for invalid in [
        "http://host",
        "wss://host",
        "https://user@host",
        "https://@host",
        "https://host?a=b",
        "https://host#x",
        "https://host/a",
        "https://host/a/..",
        "https://host/%2e/",
        "https://host\\",
        " https://host",
        "https://host\n",
    ] {
        assert!(canonical_origin(invalid).is_err(), "accepted {invalid:?}");
    }
    assert_eq!(
        canonical_origin("https://EXAMPLE.test:443").unwrap(),
        "https://example.test/"
    );
    assert_eq!(
        canonical_origin("https://[::1]:8443/").unwrap(),
        "https://[::1]:8443/"
    );
    assert_eq!(format!("{:?}", secret()), "Secret([REDACTED])");
}
#[test]
fn crud_reload_origin_and_revision_binding() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hosts.json");
    let store = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    let p = store
        .add(
            "Fixture".into(),
            "https://example.test".into(),
            secret(),
            None,
        )
        .unwrap();
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(!raw.contains(secret().expose()));
    let reloaded = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    assert_eq!(
        reloaded.snapshot(&p.id).unwrap().credential.expose(),
        secret().expose()
    );
    assert!(store
        .update(
            &p.id,
            p.revision,
            "Fixture".into(),
            "https://elsewhere.test".into(),
            None,
            None,
        )
        .is_err());
    let next = store
        .update(
            &p.id,
            p.revision,
            "Renamed".into(),
            "https://EXAMPLE.test:443/".into(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(next.revision, 2);
    assert!(!store.is_current(&p).unwrap());
    assert!(store.delete(&p.id, 1).is_err());
    assert!(store
        .update(
            &p.id,
            1,
            "Late".into(),
            p.base_url.clone(),
            Some(secret()),
            None
        )
        .is_err());
    let changed = store
        .update(
            &p.id,
            2,
            "Fresh".into(),
            "https://elsewhere.test".into(),
            Some(secret()),
            None,
        )
        .unwrap();
    store.delete(&p.id, changed.revision).unwrap();
    assert!(store.snapshot(&p.id).is_err());
    assert!(HostStore::load(path, Arc::new(FixtureCipher))
        .unwrap()
        .list()
        .unwrap()
        .is_empty());
}
#[test]
fn metadata_restart_legacy_credential_and_revision_continuity() {
    use crate::model::{Category, CodingCli, ConnectionMetadata, DesktopTransport};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hosts.json");
    let store = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    let p = store
        .add(
            "Keep local name".into(),
            "https://example.test/".into(),
            secret(),
            None,
        )
        .unwrap();
    // Saving default metadata retains the original credential context and ciphertext.
    let legacy = std::fs::read(&path).unwrap();
    assert!(!String::from_utf8_lossy(&legacy).contains("metadata"));
    let reopened = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    assert_eq!(
        reopened.snapshot(&p.id).unwrap().credential.expose(),
        secret().expose()
    );
    let metadata = ConnectionMetadata {
        display_name: None,
        category: Category::Agent,
        desktop_transport: Some(DesktopTransport::RuntimeMcp),
        coding_cli: Some(CodingCli {
            id: "assistant".into(),
            name: "Assistant".into(),
            command: "another-cli".into(),
            args: vec!["--model".into(), "some model".into()],
        }),
    };
    let next = store
        .update(
            &p.id,
            1,
            p.name.clone(),
            p.base_url.clone(),
            None,
            Some(metadata.clone()),
        )
        .unwrap();
    assert_eq!(next.revision, 2);
    assert_eq!(next.id, p.id);
    assert!(!store.is_current(&p).unwrap());
    assert!(store
        .update(
            &p.id,
            1,
            p.name.clone(),
            p.base_url.clone(),
            None,
            Some(metadata.clone())
        )
        .is_err());
    let restarted = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    let snapshot = restarted.snapshot(&p.id).unwrap();
    assert_eq!(snapshot.profile, next);
    assert_eq!(snapshot.credential.expose(), secret().expose());
    // Persisted metadata is the only source now that the runtime
    // catalog is retired — it survives restart unchanged.
    assert!(snapshot
        .profile
        .metadata
        .as_ref()
        .unwrap()
        .has_runtime_mcp());
    assert_eq!(
        next.metadata
            .as_ref()
            .unwrap()
            .coding_cli
            .as_ref()
            .unwrap()
            .command,
        "another-cli"
    );
    let disabled = restarted
        .update(
            &p.id,
            2,
            p.name.clone(),
            p.base_url.clone(),
            None,
            Some(ConnectionMetadata::default()),
        )
        .unwrap();
    assert!(!disabled
        .metadata
        .as_ref()
        .unwrap_or(&ConnectionMetadata::default())
        .has_runtime_mcp());
    assert!(snapshot
        .profile
        .metadata
        .as_ref()
        .unwrap()
        .has_runtime_mcp()); // snapshot stays frozen.
    let raw = std::fs::read(&path).unwrap();
    let mut invalid = metadata;
    invalid
        .coding_cli
        .as_mut()
        .unwrap()
        .args
        .push("bad\narg".into());
    assert!(restarted
        .update(&p.id, 3, p.name, p.base_url, None, Some(invalid))
        .is_err());
    assert_eq!(std::fs::read(path).unwrap(), raw);
    assert_eq!(restarted.list().unwrap(), vec![disabled]);
}
#[test]
fn corruption_and_wrong_context_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hosts.json");
    let store = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    store
        .add(
            "Fixture".into(),
            "https://example.test".into(),
            secret(),
            None,
        )
        .unwrap();
    let original = std::fs::read(&path).unwrap();
    for field in ["revision", "openab_pty_url", "id"] {
        let mut envelope: toml::Value =
            toml::from_str(std::str::from_utf8(&original).unwrap()).unwrap();
        envelope["connections"][0][field] = match field {
            "revision" => toml::Value::Integer(2),
            "openab_pty_url" => toml::Value::String("https://elsewhere.test/".into()),
            _ => toml::Value::String(uuid::Uuid::new_v4().to_string()),
        };
        std::fs::write(&path, toml::to_string(&envelope).unwrap()).unwrap();
        assert!(HostStore::load(path.clone(), Arc::new(FixtureCipher)).is_err());
    }
    std::fs::write(&path, b"{broken").unwrap();
    assert!(HostStore::load(path, Arc::new(FixtureCipher)).is_err());
}
#[cfg(windows)]
#[test]
fn failed_windows_replace_preserves_disk_and_memory() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hosts.json");
    let store = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    let p = store
        .add(
            "Fixture".into(),
            "https://example.test".into(),
            secret(),
            None,
        )
        .unwrap();
    let original = std::fs::read(&path).unwrap();
    let held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&path)
        .unwrap();
    assert!(store
        .update(
            &p.id,
            p.revision,
            "Changed".into(),
            p.base_url.clone(),
            None,
            Some(crate::model::ConnectionMetadata {
                display_name: None,
                category: crate::model::Category::Agent,
                ..Default::default()
            })
        )
        .is_err());
    assert_eq!(store.list().unwrap(), vec![p]);
    drop(held);
    assert_eq!(std::fs::read(path).unwrap(), original);
}
#[test]
fn concurrent_mutations_cannot_accept_two_old_revisions() {
    let dir = tempfile::tempdir().unwrap();
    let store =
        Arc::new(HostStore::load(dir.path().join("hosts.json"), Arc::new(FixtureCipher)).unwrap());
    let p = store
        .add(
            "Fixture".into(),
            "https://example.test".into(),
            secret(),
            None,
        )
        .unwrap();
    let mut workers = Vec::new();
    for _ in 0..8 {
        let store = store.clone();
        let p = p.clone();
        workers.push(std::thread::spawn(move || {
            store
                .update(&p.id, 1, "Updated".into(), p.base_url, None, None)
                .is_ok()
        }));
    }
    assert_eq!(
        workers
            .into_iter()
            .map(|w| usize::from(w.join().unwrap()))
            .sum::<usize>(),
        1
    );
}

async fn fixture(
    status: u16,
    body: String,
    extra: &str,
) -> (String, tokio::task::JoinHandle<String>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}/", listener.local_addr().unwrap());
    let extra = extra.to_string();
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut bytes = Vec::new();
        let mut block = [0; 1024];
        while !bytes.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = socket.read(&mut block).await.unwrap();
            assert!(n > 0);
            bytes.extend_from_slice(&block[..n]);
            assert!(bytes.len() < 16384);
        }
        let response=format!("HTTP/1.1 {status} Test\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n{body}",body.len());
        let _ = socket.write_all(response.as_bytes()).await;
        String::from_utf8(bytes).unwrap()
    });
    (origin, task)
}
#[tokio::test]
async fn http_status_redirect_and_body_bounds() {
    let api = AdminClient::fixture();
    for (status, expected) in [
        (401, ApiError::Auth),
        (404, ApiError::SessionMissing),
        (409, ApiError::StateChanged),
        (429, ApiError::Throttled),
        (502, ApiError::GatewayUnavailable),
        (503, ApiError::Capacity),
        (504, ApiError::GatewayUnavailable),
        (500, ApiError::Protocol),
        (302, ApiError::Protocol),
    ] {
        let (origin, task) = fixture(
            status,
            "never-return-this-sensitive-upstream-body".into(),
            "Location: http://127.0.0.1:9/stolen\r\n",
        )
        .await;
        assert_eq!(
            api.fixture_request(&origin, &secret()).await.unwrap_err(),
            expected
        );
        let request = task.await.unwrap();
        assert!(request
            .to_lowercase()
            .contains("authorization: bearer fixture-operator-credential"));
    }
    let (origin, task) = fixture(200, "x".repeat(1024 * 1024 + 1), "").await;
    assert_eq!(
        api.fixture_request(&origin, &secret()).await.unwrap_err(),
        ApiError::Protocol
    );
    // Server write may fail when bounded client closes early; no detached fixture remains.
    let _ = task.await;
}

struct TlsIdentity {
    ca_der: Vec<u8>,
    chain: Vec<rustls::pki_types::CertificateDer<'static>>,
    key: rustls::pki_types::PrivateKeyDer<'static>,
}
fn tls_identity(hostname: &str, expired: bool) -> TlsIdentity {
    use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair, KeyUsagePurpose};
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    ca_params.not_before = rcgen::date_time_ymd(2000, 1, 1);
    ca_params.not_after = rcgen::date_time_ymd(2100, 1, 1);
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let leaf_key = KeyPair::generate().unwrap();
    let mut leaf = CertificateParams::new(vec![hostname.into()]).unwrap();
    leaf.not_before = rcgen::date_time_ymd(2000, 1, 1);
    leaf.not_after = rcgen::date_time_ymd(if expired { 2001 } else { 2100 }, 1, 1);
    leaf.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    let leaf = leaf.signed_by(&leaf_key, &ca, &ca_key).unwrap();
    TlsIdentity {
        ca_der: ca.der().to_vec(),
        chain: vec![leaf.der().clone(), ca.der().clone()],
        key: rustls::pki_types::PrivatePkcs8KeyDer::from(leaf_key.serialize_der()).into(),
    }
}
/// Owns one loopback listener/task. Returns decrypted application bytes only;
/// a rejected handshake cannot populate these bytes with Authorization.
async fn tls_server(
    identity: TlsIdentity,
    response: Vec<u8>,
) -> (String, tokio::task::JoinHandle<Vec<u8>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("https://{}/", listener.local_addr().unwrap());
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(identity.chain, identity.key)
    .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let task = tokio::spawn(async move {
        let operation = async move {
            let (socket, _) = listener.accept().await.unwrap();
            let Ok(mut socket) = acceptor.accept(socket).await else {
                return Vec::new();
            };
            let mut request = Vec::new();
            let mut block = [0; 1024];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let Ok(n) = socket.read(&mut block).await else {
                    return request;
                };
                if n == 0 {
                    return request;
                };
                request.extend_from_slice(&block[..n]);
                assert!(request.len() < 16384);
            }
            let _ = socket.write_all(&response).await;
            let _ = socket.shutdown().await;
            request
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), operation)
            .await
            .expect("owned TLS fixture deadline")
    });
    (origin, task)
}
fn tls_response(status: u16, body: &[u8], extra: &str) -> Vec<u8> {
    let mut response = format!(
        "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    response.extend_from_slice(body);
    response
}
fn tls_snapshot(origin: String) -> super::profiles::HostSnapshot {
    super::profiles::HostSnapshot {
        profile: super::profiles::HostProfile {
            id: uuid::Uuid::new_v4().to_string(),
            revision: 1,
            name: "TLS Fixture".into(),
            base_url: origin,
            credential_present: true,
            metadata: None,
        },
        credential: secret(),
    }
}
#[test]
fn development_mode_defaults_off_and_survives_connection_saves() {
    use super::profiles::{ExportSelection, ImportAction, ImportSelection, TransferKind};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("connections.toml");
    let store = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    assert!(!store.development_mode().unwrap());
    let host = store
        .add("Local".into(), "https://127.0.0.1/".into(), secret(), None)
        .unwrap();
    assert!(!store.development_mode().unwrap());
    store.set_development_mode(true).unwrap();
    store
        .update(
            &host.id,
            host.revision,
            "Renamed".into(),
            host.base_url,
            None,
            None,
        )
        .unwrap();
    let reopened = HostStore::load(path, Arc::new(FixtureCipher)).unwrap();
    assert!(reopened.development_mode().unwrap());
    assert_eq!(reopened.list().unwrap()[0].name, "Renamed");
    assert_eq!(
        reopened.snapshot(&host.id).unwrap().credential.expose(),
        secret().expose()
    );
    let screen = reopened
        .save_desktop(
            None,
            None,
            "Screen".into(),
            "https://screen.test/mcp".into(),
            Some(secret()),
        )
        .unwrap();
    assert!(reopened.development_mode().unwrap());
    let host = reopened.list().unwrap().remove(0);
    let payload = reopened
        .export_snapshot(
            &[ExportSelection {
                kind: TransferKind::Host,
                id: host.id,
                expected_revision: host.revision,
            }],
            true,
        )
        .unwrap();
    let preview = reopened.preview_import(payload).unwrap();
    let key = preview.entries[0].key.clone();
    reopened
        .apply_import(
            preview,
            vec![ImportSelection {
                key,
                action: ImportAction::Update,
                credential: None,
            }],
        )
        .unwrap();
    assert!(reopened.development_mode().unwrap());
    assert_eq!(reopened.desktops().unwrap(), vec![screen]);
    reopened.set_development_mode(false).unwrap();
    assert!(!reopened.development_mode().unwrap());
}

#[tokio::test]
async fn development_tls_accepts_local_certificates_over_ip() {
    let body = br#"{"sessions":[],"draining":false}"#;
    let (origin, server) = tls_server(
        tls_identity("wrong.invalid", true),
        tls_response(200, body, ""),
    )
    .await;
    let list = AdminClient::with_development_mode(true)
        .unwrap()
        .list(&tls_snapshot(origin))
        .await
        .unwrap();
    assert!(list.sessions.is_empty());
    assert!(!server.await.unwrap().is_empty());

    let (origin, server) =
        wss_fixture(tls_identity("wrong.invalid", true), vec![wss_notice(0)], 0).await;
    let handle =
        super::session::SessionHandle::attach_development(tls_snapshot(origin), wss_grant(), 0, 1)
            .await
            .unwrap();
    handle.shutdown().await;
    server.await.unwrap();
}

#[tokio::test]
async fn native_tls_validates_ca_hostname_expiry_before_authorization() {
    let identity = tls_identity("localhost", false);
    let client = AdminClient::tls_fixture(&identity.ca_der);
    let body = br#"{"sessions":[],"draining":false}"#;
    let (origin, task) = tls_server(identity, tls_response(200, body, "")).await;
    let list = client
        .list(&tls_snapshot(origin.replace("127.0.0.1", "localhost")))
        .await
        .unwrap();
    assert!(list.sessions.is_empty());
    let request = String::from_utf8(task.await.unwrap()).unwrap();
    assert!(request.starts_with("GET /admin/sessions HTTP/1.1"));
    assert!(request
        .to_lowercase()
        .contains("authorization: bearer fixture-operator-credential"));

    for (host, expired, trust) in [
        ("localhost", false, false),
        ("wrong.invalid", false, true),
        ("localhost", true, true),
    ] {
        let identity = tls_identity(host, expired);
        let client = if trust {
            AdminClient::tls_fixture(&identity.ca_der)
        } else {
            AdminClient::new().unwrap()
        };
        let (origin, task) = tls_server(identity, tls_response(200, body, "")).await;
        let error = client
            .list(&tls_snapshot(origin.replace("127.0.0.1", "localhost")))
            .await
            .unwrap_err();
        assert_eq!(
            error,
            ApiError::Tls,
            "host={host} expired={expired} trust={trust}"
        );
        assert_eq!(error.to_string(), "TLS verification failed");
        assert!(
            task.await.unwrap().is_empty(),
            "Authorization crossed rejected TLS handshake"
        );
    }
}
#[tokio::test]
async fn authenticated_tls_redirect_never_contacts_target_and_errors_are_sanitized() {
    let sink = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let identity = tls_identity("127.0.0.1", false);
    let client = AdminClient::tls_fixture(&identity.ca_der);
    let location = format!(
        "Location: https://{}/stolen\r\n",
        sink.local_addr().unwrap()
    );
    let (origin, task) = tls_server(
        identity,
        tls_response(302, b"private-upstream-body", &location),
    )
    .await;
    let error = client.list(&tls_snapshot(origin)).await.unwrap_err();
    assert_eq!(error, ApiError::Protocol);
    assert!(!task.await.unwrap().is_empty());
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(250), sink.accept())
            .await
            .is_err()
    );
    assert!(!format!("{error:?} {error}").contains("private-upstream-body"));
    assert!(!format!("{error:?} {error}").contains(secret().expose()));
}
#[tokio::test]
async fn authenticated_tls_streamed_body_bound() {
    let identity = tls_identity("127.0.0.1", false);
    let client = AdminClient::tls_fixture(&identity.ca_der);
    // Chunked has no Content-Length, exercising the incremental body cap.
    let body = vec![b'x'; 1024 * 1024 + 1];
    let mut response = format!(
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n",
        body.len()
    )
    .into_bytes();
    response.extend_from_slice(&body);
    response.extend_from_slice(b"\r\n0\r\n\r\n");
    let (origin, task) = tls_server(identity, response).await;
    assert_eq!(
        client.list(&tls_snapshot(origin)).await.unwrap_err(),
        ApiError::Protocol
    );
    assert!(!task.await.unwrap().is_empty());
}

fn wss_grant() -> super::api::SessionGrant {
    super::api::SessionGrant {
        session: "fixture".into(),
        generation: 2,
        token: Secret::new("a".repeat(64)).unwrap(),
        token_expires_in_secs: 100,
    }
}
fn wss_notice(offset: u64) -> tokio_tungstenite::tungstenite::Message {
    tokio_tungstenite::tungstenite::Message::Text(serde_json::json!({"v":1,"type":"attach-notice","stream_offset":offset,"ephemeral_workspace":true,"teardown_best_effort":true}).to_string())
}
#[tokio::test]
async fn preview_explicit_create_conflict_disarms_cleanup_and_never_attaches() {
    use super::{
        screenshot::{self, Mode},
        session::SessionError,
        ShellOwnership,
    };
    #[derive(Default)]
    struct Owned(std::sync::atomic::AtomicUsize);
    impl ShellOwnership for Owned {
        fn mark(&self, _: &str) -> Result<(), SessionError> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
        fn unmark(&self, _: &str) {
            self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let identity = tls_identity("127.0.0.1", false);
    let api = AdminClient::tls_fixture(&identity.ca_der);
    let (origin, server) = tls_server(identity, tls_response(409, b"{}", "")).await;
    let ownership = Arc::new(Owned::default());
    let (_cancel, rx) = tokio::sync::watch::channel(0u64);
    let result = screenshot::run(
        &api,
        tls_snapshot(origin),
        Mode::Screenshot,
        ownership.clone(),
        rx,
        |_, _, _, _| async { panic!("conflicting Shell must not attach") },
    )
    .await;
    assert!(matches!(result, Err(SessionError::StateChanged)));
    assert_eq!(ownership.0.load(std::sync::atomic::Ordering::SeqCst), 0);
    let request = String::from_utf8(server.await.unwrap()).unwrap();
    assert!(request.starts_with("POST /admin/sessions HTTP/1.1"));
}
#[tokio::test]
async fn preview_cancel_during_attach_awaits_bounded_delete_before_returning() {
    use super::{
        screenshot::{self, Mode},
        session::SessionError,
        ShellOwnership,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    #[derive(Default)]
    struct Owned(std::sync::Mutex<std::collections::HashSet<String>>);
    impl ShellOwnership for Owned {
        fn mark(&self, name: &str) -> Result<(), SessionError> {
            self.0.lock().unwrap().insert(name.into());
            Ok(())
        }
        fn unmark(&self, name: &str) {
            self.0.lock().unwrap().remove(name);
        }
    }
    let identity = tls_identity("127.0.0.1", false);
    let api = AdminClient::tls_fixture(&identity.ca_der);
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(identity.chain, identity.key)
    .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = tls_snapshot(format!("https://{}/", listener.local_addr().unwrap()));
    let delete_seen = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let server = {
        let delete_seen = delete_seen.clone();
        let release = release.clone();
        tokio::spawn(async move {
            let mut created = String::new();
            for index in 0..2 {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = acceptor.accept(socket).await.unwrap();
                let mut bytes = Vec::new();
                let mut block = [0; 2048];
                let (end, length) = loop {
                    let n = socket.read(&mut block).await.unwrap();
                    assert!(n > 0);
                    bytes.extend_from_slice(&block[..n]);
                    if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = std::str::from_utf8(&bytes[..end]).unwrap();
                        let length = headers
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        break (end + 4, length);
                    }
                };
                while bytes.len() < end + length {
                    let n = socket.read(&mut block).await.unwrap();
                    assert!(n > 0);
                    bytes.extend_from_slice(&block[..n]);
                }
                let request = std::str::from_utf8(&bytes).unwrap();
                let body = if index == 0 {
                    assert!(request.starts_with("POST /admin/sessions HTTP/1.1"));
                    let value: serde_json::Value = serde_json::from_slice(&bytes[end..]).unwrap();
                    assert_eq!(value.as_object().unwrap().len(), 1);
                    created = value["name"].as_str().unwrap().to_owned();
                    assert!(created.starts_with("mcshot-"));
                    serde_json::to_vec(&serde_json::json!({"session":created,"generation":1,"token":"a".repeat(64),"token_expires_in_secs":3600})).unwrap()
                } else {
                    assert!(
                        request.starts_with(&format!("DELETE /admin/sessions/{created} HTTP/1.1"))
                    );
                    // Hold the DELETE response: the operation must stay
                    // pending until this bounded cleanup lands.
                    delete_seen.notify_one();
                    release.notified().await;
                    b"{}".to_vec()
                };
                socket
                    .write_all(&tls_response(200, &body, ""))
                    .await
                    .unwrap();
                let _ = socket.shutdown().await;
            }
        })
    };
    let ownership = Arc::new(Owned::default());
    let (cancel, rx) = tokio::sync::watch::channel(0u64);
    let (entered, wait) = tokio::sync::oneshot::channel();
    let mut operation = std::pin::pin!(screenshot::run(
        &api,
        host,
        Mode::Screenshot,
        ownership.clone(),
        rx,
        |_, _, _, _| async {
            let _ = entered.send(());
            std::future::pending().await
        },
    ));
    // Drive the operation until cancellation lands and the bounded DELETE
    // is in flight; the server holds its response, so `operation` cannot
    // have returned yet.
    tokio::select! {
        result = &mut operation => panic!("operation finished early: {result:?}"),
        _ = async {
            wait.await.unwrap();
            cancel.send_replace(1);
            tokio::time::timeout(std::time::Duration::from_secs(10), delete_seen.notified())
                .await
                .expect("DELETE never arrived");
        } => {}
    }
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(150), &mut operation)
            .await
            .is_err(),
        "operation returned before the bounded DELETE completed"
    );
    release.notify_one();
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), &mut operation)
        .await
        .unwrap();
    assert!(matches!(result, Err(SessionError::Cancelled)));
    server.await.unwrap();
    // The mark is released inside the awaited DELETE, before return.
    assert!(ownership.0.lock().unwrap().is_empty());
}
#[tokio::test]
async fn ephemeral_open_pending_attach_times_out_then_awaits_bounded_delete() {
    use super::{ephemeral::EphemeralShell, session::SessionError, ShellOwnership};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    #[derive(Default)]
    struct Owned(std::sync::Mutex<std::collections::HashSet<String>>);
    impl ShellOwnership for Owned {
        fn mark(&self, name: &str) -> Result<(), SessionError> {
            self.0.lock().unwrap().insert(name.into());
            Ok(())
        }
        fn unmark(&self, name: &str) {
            self.0.lock().unwrap().remove(name);
        }
    }
    let identity = tls_identity("127.0.0.1", false);
    let api = AdminClient::tls_fixture(&identity.ca_der);
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(identity.chain, identity.key)
    .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = tls_snapshot(format!("https://{}/", listener.local_addr().unwrap()));
    let delete_seen = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let server = {
        let delete_seen = delete_seen.clone();
        let release = release.clone();
        tokio::spawn(async move {
            let mut created = String::new();
            for index in 0..2 {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = acceptor.accept(socket).await.unwrap();
                let mut bytes = Vec::new();
                let mut block = [0; 2048];
                let (end, length) = loop {
                    let n = socket.read(&mut block).await.unwrap();
                    assert!(n > 0);
                    bytes.extend_from_slice(&block[..n]);
                    if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = std::str::from_utf8(&bytes[..end]).unwrap();
                        let length = headers
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        break (end + 4, length);
                    }
                };
                while bytes.len() < end + length {
                    let n = socket.read(&mut block).await.unwrap();
                    assert!(n > 0);
                    bytes.extend_from_slice(&block[..n]);
                }
                let request = std::str::from_utf8(&bytes).unwrap();
                let body = if index == 0 {
                    assert!(request.starts_with("POST /admin/sessions HTTP/1.1"));
                    let value: serde_json::Value = serde_json::from_slice(&bytes[end..]).unwrap();
                    created = value["name"].as_str().unwrap().to_owned();
                    serde_json::to_vec(&serde_json::json!({"session":created,"generation":1,"token":"a".repeat(64),"token_expires_in_secs":3600})).unwrap()
                } else {
                    assert!(
                        request.starts_with(&format!("DELETE /admin/sessions/{created} HTTP/1.1"))
                    );
                    delete_seen.notify_one();
                    release.notified().await;
                    b"{}".to_vec()
                };
                socket
                    .write_all(&tls_response(200, &body, ""))
                    .await
                    .unwrap();
                let _ = socket.shutdown().await;
            }
        })
    };
    let ownership = Arc::new(Owned::default());
    // A pending attach hits the caller-supplied absolute deadline, then the
    // bounded DELETE is awaited before `open` resolves. Drive `open` until
    // the server sees the DELETE; its held response keeps `open` pending.
    let mut open = std::pin::pin!(EphemeralShell::open(
        &api,
        host,
        ownership.clone(),
        |_, _, _, _| async { std::future::pending().await },
        tokio::time::Instant::now() + std::time::Duration::from_millis(200),
        None,
    ));
    tokio::select! {
        result = &mut open => panic!("open finished before cleanup: {:?}", result.err()),
        _ = async {
            tokio::time::timeout(std::time::Duration::from_secs(10), delete_seen.notified())
                .await
                .expect("DELETE never arrived");
        } => {}
    }
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(150), &mut open)
            .await
            .is_err(),
        "open resolved before the bounded DELETE completed"
    );
    release.notify_one();
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), &mut open)
        .await
        .unwrap();
    assert!(matches!(result, Err(SessionError::Timeout)));
    server.await.unwrap();
    assert!(ownership.0.lock().unwrap().is_empty());
}
#[tokio::test]
async fn broker_exchange_returns_the_framed_reply_verbatim() {
    use super::{broker, session::SessionHandle};
    use tokio_tungstenite::tungstenite::Message;
    let identity = tls_identity("127.0.0.1", false);
    let ca = identity.ca_der.clone();
    let nonce = "f".repeat(32);
    let reply = r#"{"ok":true,"adapters":1,"targets":[null],"urls":[null]}"#;
    let output = format!("ARTTERM_TOOLS_READY:{nonce}\nARTTERM_TOOLS_RESULT:{nonce}:{reply}\n");
    let (origin, server) = wss_fixture(
        identity,
        vec![wss_notice(0), Message::Binary(output.into_bytes())],
        0,
    )
    .await;
    let handle = SessionHandle::tls_fixture_attach(tls_snapshot(origin), wss_grant(), 0, 1, &ca)
        .await
        .unwrap();
    let status = broker::exchange_with_nonce(&handle, "work-shell", b"{}", &nonce)
        .await
        .unwrap();
    assert!(status.is_cleared());
    assert_eq!(status.targets().len(), 1);
    // The typed status serializes back to the exact broker reply shape.
    assert_eq!(
        serde_json::to_value(&status).unwrap(),
        serde_json::from_str::<serde_json::Value>(reply).unwrap()
    );
    handle.shutdown().await;
    server.await.unwrap();
}
#[tokio::test]
async fn broker_exchange_rejects_malformed_result_before_a_valid_one() {
    use super::{broker, session::SessionError, session::SessionHandle};
    use tokio_tungstenite::tungstenite::Message;
    let identity = tls_identity("127.0.0.1", false);
    let ca = identity.ca_der.clone();
    let nonce = "e".repeat(32);
    let valid = r#"{"ok":true,"adapters":1,"targets":[null],"urls":[null]}"#;
    // Syntactically valid JSON that fails BrokerStatus boundary validation:
    // serde's sequence form for the reply object.
    let invalid_status = r#"[true,1,[null]]"#;
    // Same poll: malformed RESULT lines — bad JSON and invalid status —
    // followed by a valid RESULT must fail; every line is parsed as a
    // typed status as consumed, not just the last one.
    let same_poll = format!(
        "ARTTERM_TOOLS_READY:{nonce}\nARTTERM_TOOLS_RESULT:{nonce}:not-json\nARTTERM_TOOLS_RESULT:{nonce}:{invalid_status}\nARTTERM_TOOLS_RESULT:{nonce}:{valid}\n"
    );
    let (origin, server) = wss_fixture(
        identity,
        vec![wss_notice(0), Message::Binary(same_poll.into_bytes())],
        0,
    )
    .await;
    let handle = SessionHandle::tls_fixture_attach(tls_snapshot(origin), wss_grant(), 0, 1, &ca)
        .await
        .unwrap();
    assert!(matches!(
        broker::exchange_with_nonce(&handle, "work-shell", b"{}", &nonce).await,
        Err(SessionError::Protocol)
    ));
    handle.shutdown().await;
    server.await.unwrap();
    // Separate frames: an invalid-status RESULT still fails before the
    // valid one can ever be consumed — poll boundaries change nothing.
    let identity = tls_identity("127.0.0.1", false);
    let ca = identity.ca_der.clone();
    let (origin, server) = wss_fixture(
        identity,
        vec![
            wss_notice(0),
            Message::Binary(
                format!(
                    "ARTTERM_TOOLS_READY:{nonce}\nARTTERM_TOOLS_RESULT:{nonce}:{invalid_status}\n"
                )
                .into_bytes(),
            ),
            Message::Binary(format!("ARTTERM_TOOLS_RESULT:{nonce}:{valid}\n").into_bytes()),
        ],
        0,
    )
    .await;
    let handle = SessionHandle::tls_fixture_attach(tls_snapshot(origin), wss_grant(), 0, 1, &ca)
        .await
        .unwrap();
    assert!(matches!(
        broker::exchange_with_nonce(&handle, "work-shell", b"{}", &nonce).await,
        Err(SessionError::Protocol)
    ));
    handle.shutdown().await;
    server.await.unwrap();
}
#[tokio::test]
async fn preview_burst_larger_than_terminal_queue_is_acknowledged_without_slow_consumer() {
    use super::session::{OutputEvent, SessionHandle};
    use tokio_tungstenite::tungstenite::Message;
    let identity = tls_identity("127.0.0.1", false);
    let ca = identity.ca_der.clone();
    let bytes = vec![b'x'; 2 * 1024 * 1024];
    let mut frames = vec![wss_notice(0)];
    frames.extend(bytes.chunks(32768).map(|b| Message::Binary(b.to_vec())));
    let (origin, server) = wss_fixture(identity, frames, 0).await;
    let handle = SessionHandle::tls_fixture_attach(tls_snapshot(origin), wss_grant(), 0, 1, &ca)
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let mut received = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while received.len() < bytes.len() {
            let poll = handle.poll().unwrap();
            assert!(poll.ended.is_none(), "{:?}", poll.ended);
            for event in poll.events {
                if let OutputEvent::Bytes {
                    bytes, start, end, ..
                } = event
                {
                    assert_eq!(start, received.len() as u64);
                    assert_eq!(end, start + bytes.len() as u64);
                    received.extend(bytes);
                }
            }
            if poll.batch_id != 0 {
                handle.ack(poll.batch_id, 1).unwrap();
            }
            if received.len() < bytes.len() {
                handle.wait_output().await;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(received, bytes);
    handle.shutdown().await;
    let input = server.await.unwrap();
    assert!(!input.iter().any(|m| matches!(m, Message::Binary(_))));
}

#[tokio::test]
async fn native_same_retained_token_resumes_from_ack_without_admin_renew() {
    use super::session::{OutputEvent, SessionHandle};
    use tokio_tungstenite::tungstenite::Message;
    let identity = tls_identity("127.0.0.1", false);
    let ca = identity.ca_der.clone();
    let (origin, server) = wss_fixture(
        identity,
        vec![wss_notice(0), Message::Binary(b"abc".to_vec())],
        0,
    )
    .await;
    let mut handle =
        SessionHandle::tls_fixture_attach(tls_snapshot(origin), wss_grant(), 0, 1, &ca)
            .await
            .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let poll = handle.poll().unwrap();
            let received = poll
                .events
                .iter()
                .any(|e| matches!(e, OutputEvent::Bytes { .. }));
            if poll.batch_id != 0 {
                handle.ack(poll.batch_id, 1).unwrap();
            }
            if received {
                break;
            }
            handle.wait_output().await;
        }
    })
    .await
    .unwrap();
    let cursor = handle.rendered_cursor().unwrap();
    assert_eq!(cursor, 3);
    let mut binding = handle.binding().clone();
    let token = handle.take_token().unwrap();
    handle.shutdown().await;
    server.await.unwrap();
    let identity = tls_identity("127.0.0.1", false);
    let ca = identity.ca_der.clone();
    let (origin, server) = wss_fixture(
        identity,
        vec![wss_notice(3), Message::Binary(b"def".to_vec())],
        cursor,
    )
    .await;
    binding.profile.base_url = origin;
    let handle = SessionHandle::tls_fixture_attach_token(binding, token, cursor, 2, &ca)
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let poll = handle.poll().unwrap();
            let bytes: Vec<_> = poll
                .events
                .iter()
                .filter_map(|e| {
                    if let OutputEvent::Bytes {
                        bytes, historical, ..
                    } = e
                    {
                        assert!(!historical);
                        Some(bytes.clone())
                    } else {
                        None
                    }
                })
                .flatten()
                .collect();
            if poll.batch_id != 0 {
                handle.ack(poll.batch_id, 2).unwrap();
            }
            if !bytes.is_empty() {
                assert_eq!(bytes, b"def");
                break;
            }
            handle.wait_output().await;
        }
    })
    .await
    .unwrap();
    handle.shutdown().await;
    server.await.unwrap();
}
async fn wss_fixture(
    identity: TlsIdentity,
    messages: Vec<tokio_tungstenite::tungstenite::Message>,
    expected_since: u64,
) -> (
    String,
    tokio::task::JoinHandle<Vec<tokio_tungstenite::tungstenite::Message>>,
) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("https://{}/", listener.local_addr().unwrap());
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(identity.chain, identity.key)
    .unwrap();
    let task = tokio::spawn(async move {
        tokio::time::timeout(std::time::Duration::from_secs(8),async move {
            let (socket,_)=listener.accept().await.unwrap();let socket=tokio_rustls::TlsAcceptor::from(Arc::new(config)).accept(socket).await.unwrap();
            let mut socket=tokio_tungstenite::accept_hdr_async(socket,move|request:&Request,response:Response| {
                assert_eq!(request.uri().to_string(),format!("/pty/fixture?since={expected_since}"));
                assert_eq!(request.headers().get("authorization").unwrap().to_str().unwrap(),format!("Bearer {}","a".repeat(64)));
                assert!(!request.headers().contains_key("sec-websocket-protocol"));Ok(response)
            }).await.unwrap();
            for message in messages {if socket.send(message).await.is_err(){return Vec::new();}}
            let mut input=Vec::new();
            while let Some(Ok(message))=socket.next().await {
                let detach=matches!(&message,tokio_tungstenite::tungstenite::Message::Text(text) if text.contains("detach"));
                input.push(message);if detach {let _=socket.close(None).await;break;}
            }input
        }).await.expect("owned WSS fixture deadline")
    });
    (origin, task)
}
#[tokio::test]
async fn native_wss_historical_gap_ack_and_live_input_are_byte_exact() {
    use super::session::{OutputEvent, SessionError, SessionHandle};
    use tokio_tungstenite::tungstenite::Message;
    let identity = tls_identity("127.0.0.1", false);
    let ca = identity.ca_der.clone();
    let replay = b"\x1b[6n\xe4\xbd".to_vec();
    let (origin, task) = wss_fixture(
        identity,
        vec![
            Message::Text("{\"v\":1,\"type\":\"gap\",\"bytes_dropped\":2}".into()),
            wss_notice(9),
            Message::Binary(replay.clone()),
            Message::Binary(vec![0xa0, b'!']),
        ],
        2,
    )
    .await;
    let handle = SessionHandle::tls_fixture_attach(tls_snapshot(origin), wss_grant(), 2, 7, &ca)
        .await
        .unwrap();
    let mut all: Vec<u8> = Vec::new();
    let mut historical: Vec<u8> = Vec::new();
    let mut live: Vec<u8> = Vec::new();
    let mut saw_gap = false;
    for _ in 0..100 {
        let poll = handle.poll().unwrap();
        for event in &poll.events {
            match event {
                OutputEvent::Gap {
                    bytes_dropped,
                    resume_offset,
                } => {
                    assert_eq!((*bytes_dropped, *resume_offset), (2, 4));
                    saw_gap = true
                }
                OutputEvent::Bytes {
                    bytes,
                    historical: is_history,
                    ..
                } => {
                    all.extend(bytes);
                    if *is_history {
                        historical.extend(bytes)
                    } else {
                        live.extend(bytes)
                    }
                }
                _ => {}
            }
        }
        if poll.batch_id != 0 {
            assert!(matches!(handle.poll(), Err(SessionError::Busy)));
            assert!(handle.ack(poll.batch_id, 6).is_err());
            handle.ack(poll.batch_id, 7).unwrap();
        }
        if all.len() == replay.len() + 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(saw_gap);
    assert_eq!(all, [replay, vec![0xa0, b'!']].concat());
    assert_eq!(historical.len(), 5);
    assert_eq!(live.len(), 3);
    assert_eq!(handle.rendered_cursor().unwrap(), 12);
    // Renderer sees historical CPR and must suppress its automatic reply. Only
    // deliberate live input is admitted; no backend-generated replay replies.
    handle.write(b"live-only").unwrap();
    handle.resize(40, 120).unwrap();
    handle.ping().unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    handle.shutdown().await;
    let input = task.await.unwrap();
    let binary: Vec<_> = input
        .iter()
        .filter_map(|m| {
            if let Message::Binary(b) = m {
                Some(b.clone())
            } else {
                None
            }
        })
        .collect();
    assert_eq!(binary, vec![b"live-only".to_vec()]);
    assert!(input
        .iter()
        .any(|m| matches!(m,Message::Text(t) if t.contains("resize"))));
    assert!(input
        .iter()
        .any(|m| matches!(m,Message::Text(t) if t.contains("detach"))));
}
#[tokio::test]
async fn native_wss_official_notice_needs_no_custom_identity() {
    use super::session::SessionHandle;
    let identity = tls_identity("127.0.0.1", false);
    let ca = identity.ca_der.clone();
    let (origin, task) = wss_fixture(identity, vec![wss_notice(0)], 0).await;
    let handle = SessionHandle::tls_fixture_attach(tls_snapshot(origin), wss_grant(), 0, 1, &ca)
        .await
        .unwrap();
    handle.shutdown().await;
    let _ = task.await;
}
#[tokio::test]
async fn native_wss_tls_rejection_and_redirect_never_leak_token() {
    use super::session::{SessionError, SessionHandle};
    for (hostname, expired, trust) in [
        ("wrong.invalid", false, true),
        ("127.0.0.1", true, true),
        ("127.0.0.1", false, false),
    ] {
        let identity = tls_identity(hostname, expired);
        let ca = identity.ca_der.clone();
        let (origin, task) = tls_server(identity, tls_response(200, b"unused", "")).await;
        let result = if trust {
            SessionHandle::tls_fixture_attach(tls_snapshot(origin), wss_grant(), 0, 1, &ca).await
        } else {
            SessionHandle::attach(tls_snapshot(origin), wss_grant(), 0, 1).await
        };
        assert!(matches!(result, Err(SessionError::Tls)));
        assert!(task.await.unwrap().is_empty());
    }
    let sink = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let identity = tls_identity("127.0.0.1", false);
    let ca = identity.ca_der.clone();
    let location = format!("Location: wss://{}/stolen\r\n", sink.local_addr().unwrap());
    let (origin, task) = tls_server(
        identity,
        tls_response(302, b"private-upstream-body", &location),
    )
    .await;
    let result =
        SessionHandle::tls_fixture_attach(tls_snapshot(origin), wss_grant(), 0, 1, &ca).await;
    assert!(matches!(result, Err(SessionError::Protocol)));
    let request = String::from_utf8(task.await.unwrap()).unwrap();
    assert!(request.starts_with("GET /pty/fixture?since=0 HTTP/1.1"));
    assert!(!request.contains("token="));
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(250), sink.accept())
            .await
            .is_err()
    );
}
#[tokio::test]
async fn native_wss_operator_close_is_local_and_never_replays_input() {
    use super::session::{SessionError, SessionHandle};
    use tokio_tungstenite::tungstenite::{
        protocol::{frame::coding::CloseCode, CloseFrame},
        Message,
    };
    let identity = tls_identity("127.0.0.1", false);
    let ca = identity.ca_der.clone();
    let (origin, task) = wss_fixture(
        identity,
        vec![
            wss_notice(0),
            Message::Close(Some(CloseFrame {
                code: CloseCode::Library(4008),
                reason: "fixture".into(),
            })),
        ],
        0,
    )
    .await;
    let handle = SessionHandle::tls_fixture_attach(tls_snapshot(origin), wss_grant(), 0, 1, &ca)
        .await
        .unwrap();
    let mut ended = None;
    for _ in 0..100 {
        let poll = handle.poll().unwrap();
        if poll.batch_id != 0 {
            handle.ack(poll.batch_id, 1).unwrap();
        }
        if poll.ended.is_some() {
            ended = poll.ended;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(ended, Some(SessionError::OperatorKilled));
    assert!(!handle.is_live().unwrap()); // Actual ended WSS owner, no poll probe.
    assert!(handle.write(b"must-not-replay").is_err());
    handle.shutdown().await;
    let messages = task.await.unwrap();
    assert!(!messages.iter().any(|m| matches!(m, Message::Binary(_))));
}

#[tokio::test]
async fn recovery_same_token_attach_is_three_attempts_and_cancellation_releases_flight() {
    use super::session::{Recovery, SessionError};
    let recovery = Recovery::default();
    let (_cancel, rx) = tokio::sync::watch::channel(false);
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let result = recovery
        .resume(rx, || {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { Err(SessionError::Transport) }
        })
        .await;
    assert!(matches!(result, Err(SessionError::RetryExhausted)));
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 3);
    for _ in 0..2 {
        let (_cancel, rx) = tokio::sync::watch::channel(true);
        let result = recovery
            .resume(rx, || async {
                panic!("cancelled recovery must not attach")
            })
            .await;
        assert!(matches!(result, Err(SessionError::Cancelled)));
    }
    let (_cancel, rx) = tokio::sync::watch::channel(false);
    let result = recovery
        .resume(rx, || async { Err(SessionError::Auth) })
        .await;
    assert!(matches!(result, Err(SessionError::Auth)));
}
#[tokio::test]
async fn native_https_official_list_does_not_require_custom_fields() {
    let identity = tls_identity("127.0.0.1", false);
    let client = AdminClient::tls_fixture(&identity.ca_der);
    let body=serde_json::to_vec(&serde_json::json!({"sessions":[{"name":"fixture","generation":1,"alive":true,"attached":false,"bytes_written":0,"tier":"tier1","teardown_best_effort":true,"absolute_ttl_best_effort":true}],"draining":false})).unwrap();
    let (origin, task) = tls_server(identity, tls_response(200, &body, "")).await;
    let list = client.list(&tls_snapshot(origin)).await.unwrap();
    assert_eq!(list.sessions[0].name, "fixture");
    let request = String::from_utf8(task.await.unwrap()).unwrap();
    assert!(request.starts_with("GET /admin/sessions HTTP/1.1"));
    assert!(!request.contains("POST"));
}
#[tokio::test]
async fn native_wss_oversize_frame_is_bounded_and_closes_without_input_replay() {
    use super::session::{SessionError, SessionHandle};
    use tokio_tungstenite::tungstenite::Message;
    let identity = tls_identity("127.0.0.1", false);
    let ca = identity.ca_der.clone();
    let (origin, task) = wss_fixture(
        identity,
        vec![wss_notice(0), Message::Binary(vec![42; 256 * 1024 + 1])],
        0,
    )
    .await;
    let handle = SessionHandle::tls_fixture_attach(tls_snapshot(origin), wss_grant(), 0, 1, &ca)
        .await
        .unwrap();
    let mut ended = None;
    for _ in 0..100 {
        let poll = handle.poll().unwrap();
        if poll.batch_id != 0 {
            handle.ack(poll.batch_id, 1).unwrap();
        }
        if poll.ended.is_some() {
            ended = poll.ended;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(ended, Some(SessionError::Capacity));
    handle.shutdown().await;
    let messages = task.await.unwrap();
    assert!(!messages.iter().any(|m| matches!(m, Message::Binary(_))));
}

#[tokio::test]
async fn explicit_official_renew_is_one_post_without_custom_conditions() {
    let identity = tls_identity("127.0.0.1", false);
    let client = AdminClient::tls_fixture(&identity.ca_der);
    let body=serde_json::to_vec(&serde_json::json!({"session":"fixture","generation":3,"token":"a".repeat(64),"token_expires_in_secs":3600})).unwrap();
    let (origin, task) = tls_server(identity, tls_response(200, &body, "")).await;
    let grant = client
        .renew(&tls_snapshot(origin), "fixture")
        .await
        .unwrap();
    assert_eq!(grant.generation, 3);
    let request = String::from_utf8(task.await.unwrap()).unwrap();
    assert!(request.starts_with("POST /admin/sessions/fixture/renew HTTP/1.1"));
    assert!(!request.contains("expected_"));
}
#[test]
fn single_toml_empty_sources_and_no_json_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("connections.toml");
    std::fs::write(
        dir.path().join("runtime-hosts-v1.json"),
        b"private old store ignored",
    )
    .unwrap();
    assert!(HostStore::load(path.clone(), Arc::new(FixtureCipher))
        .unwrap()
        .list()
        .unwrap()
        .is_empty());
    assert!(!path.exists());
    for source in [
        "",
        " \n# comment\n",
        "connections = []",
        "schema_version = 4\nconnections = []",
        "schema_version = 5\nconnections = []",
    ] {
        std::fs::write(&path, source).unwrap();
        assert!(HostStore::load(path.clone(), Arc::new(FixtureCipher))
            .unwrap()
            .list()
            .unwrap()
            .is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
    }
    for source in ["schema_version = 5", "password = 'secret'", "{invalid"] {
        std::fs::write(&path, source).unwrap();
        assert!(HostStore::load(path.clone(), Arc::new(FixtureCipher)).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
    }
    std::fs::write(&path, vec![b' '; 1024 * 1024 + 1]).unwrap();
    assert!(HostStore::load(path, Arc::new(FixtureCipher)).is_err());
}
fn legacy_toml() -> &'static str {
    "schema_version = 4\n[[connections]]\nid = 'legacy-host'\nname = 'Legacy'\nopenab_pty_url = 'https://example.test/'\ncategory = 'host'\n"
}
#[test]
fn single_toml_missing_credential_edit_export_import_and_fill() {
    use super::profiles::{ExportSelection, ImportAction, ImportSelection};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("connections.toml");
    std::fs::write(&path, legacy_toml()).unwrap();
    let store = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    let p = store.list().unwrap().remove(0);
    assert!(!p.credential_present);
    assert!(store.snapshot(&p.id).is_err());
    let p = store
        .update(
            &p.id,
            p.revision,
            "Edited".into(),
            p.base_url.clone(),
            None,
            None,
        )
        .unwrap();
    assert!(!p.credential_present);
    let payload = store
        .export_snapshot(
            &[ExportSelection {
                kind: crate::openab::profiles::TransferKind::Host,
                id: p.id.clone(),
                expected_revision: p.revision,
            }],
            true,
        )
        .unwrap();
    assert!(payload.entries[0].credential.is_none());
    let encrypted_payload = store
        .export_snapshot(
            &[ExportSelection {
                kind: crate::openab::profiles::TransferKind::Host,
                id: p.id.clone(),
                expected_revision: p.revision,
            }],
            true,
        )
        .unwrap();
    assert!(super::transfer::encode(
        encrypted_payload,
        Some(zeroize::Zeroizing::new("fixture-password".into()))
    )
    .is_err());
    let preview = store.preview_import(payload).unwrap();
    let key = preview.entries[0].key.clone();
    let result = store
        .apply_import(
            preview,
            vec![ImportSelection {
                key,
                action: ImportAction::Update,
                credential: None,
            }],
        )
        .unwrap();
    let p = &result.profiles[0];
    assert!(!p.credential_present);
    let p = store
        .update(
            &p.id,
            p.revision,
            p.name.clone(),
            p.base_url.clone(),
            Some(secret()),
            None,
        )
        .unwrap();
    assert_eq!(p.id, "legacy-host");
    let bytes = std::fs::read_to_string(&path).unwrap();
    assert!(bytes.contains("schema_version = 5"));
    assert!(bytes.contains("credential_ciphertext"));
    assert!(!bytes.contains(secret().expose()));
    let reopened = HostStore::load(path, Arc::new(FixtureCipher)).unwrap();
    assert_eq!(reopened.list().unwrap(), vec![p.clone()]);
    assert_eq!(
        reopened.snapshot(&p.id).unwrap().credential.expose(),
        secret().expose()
    );
}
#[test]
fn single_toml_external_changes_refuse_stale_operations() {
    for replacement in [
        None,
        Some(""),
        Some("# changed\n"),
        Some("connections = []"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("connections.toml");
        let store = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
        let p = store
            .add(
                "Fixture".into(),
                "https://example.test/".into(),
                secret(),
                None,
            )
            .unwrap();
        // A REAL desktop id: `desktop()` must fail via ensure_source,
        // not via the unknown-id lookup — otherwise this assertion
        // would pass even with the fingerprint check removed.
        let screen = store
            .save_desktop(
                None,
                None,
                "Screen".into(),
                "https://screen.test/mcp".into(),
                Some(secret()),
            )
            .unwrap();
        assert!(store.desktop(&screen.id).is_ok());
        match replacement {
            Some(text) => std::fs::write(&path, text).unwrap(),
            None => std::fs::remove_file(&path).unwrap(),
        }
        assert!(matches!(store.snapshot(&p.id), Err(ApiError::StateChanged)));
        assert!(matches!(store.is_current(&p), Err(ApiError::StateChanged)));
        // Every snapshot-backed reader shares the same fingerprint check:
        // hosts, desktops and the development flag can never drift.
        assert!(matches!(store.list(), Err(ApiError::StateChanged)));
        assert!(matches!(store.desktops(), Err(ApiError::StateChanged)));
        assert!(matches!(
            store.development_mode(),
            Err(ApiError::StateChanged)
        ));
        assert!(matches!(
            store.desktop(&screen.id),
            Err(ApiError::StateChanged)
        ));
        assert!(matches!(
            store.delete(&p.id, p.revision),
            Err(ApiError::StateChanged)
        ));
        assert!(matches!(
            store.add("Fresh".into(), "https://fresh.test/".into(), secret(), None),
            Err(ApiError::StateChanged)
        ));
        assert!(HostStore::load(path.clone(), Arc::new(FixtureCipher))
            .unwrap()
            .list()
            .unwrap()
            .is_empty());
        match replacement {
            Some(text) => assert_eq!(std::fs::read_to_string(path).unwrap(), text),
            None => assert!(!path.exists()),
        }
    }
}

#[test]
fn external_source_io_failures_keep_storage_or_protocol_errors() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("connections.toml");
    let store = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    store
        .add("Host".into(), "https://host.test".into(), secret(), None)
        .unwrap();
    // An over-bound external file is a Protocol violation, never a
    // fingerprint conflict — ensure_source must not flatten it into
    // StateChanged.
    std::fs::write(&path, vec![b' '; 1024 * 1024 + 1]).unwrap();
    assert!(matches!(store.list(), Err(ApiError::Protocol)));
    // A symlinked catalog path is an OS-level hazard (Storage), also
    // distinct from StateChanged.
    #[cfg(unix)]
    {
        std::fs::remove_file(&path).unwrap();
        let target = dir.path().join("target.toml");
        std::fs::write(&target, "connections = []\n").unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(matches!(store.list(), Err(ApiError::Storage)));
        assert!(matches!(store.desktops(), Err(ApiError::Storage)));
    }
}

#[cfg(unix)]
#[test]
fn lock_dir_permissions_are_tightened_and_link_squatting_fails() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("connections.toml");
    let store = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    store
        .add("Host".into(), "https://host.test".into(), secret(), None)
        .unwrap();
    let lock_dir = dir.path().join(".art-term-lock");
    let lock = lock_dir.join("lock");
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    // Creation is owner-only up front: dir 0700, sidecar 0600.
    assert_eq!(mode(&lock_dir), 0o700);
    assert_eq!(mode(&lock), 0o600);
    // A pre-loosened directory/sidecar is tightened in place on the
    // next save — it is our reserved namespace, never a secrets file.
    std::fs::set_permissions(&lock_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o644)).unwrap();
    store
        .add(
            "Second".into(),
            "https://second.test".into(),
            secret(),
            None,
        )
        .unwrap();
    assert_eq!(mode(&lock_dir), 0o700);
    assert_eq!(mode(&lock), 0o600);
    // A symlink squatting on the lock DIRECTORY is a loud Storage
    // error, not a silent follow.
    std::fs::remove_dir_all(&lock_dir).unwrap();
    let elsewhere = dir.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &lock_dir).unwrap();
    let before = std::fs::read(&path).unwrap();
    assert!(matches!(
        store.add("Third".into(), "https://third.test".into(), secret(), None),
        Err(ApiError::Storage)
    ));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    // A symlinked `lock` sidecar is rejected by O_NOFOLLOW.
    std::fs::remove_file(&lock_dir).unwrap();
    std::fs::create_dir(&lock_dir).unwrap();
    let real_lock = dir.path().join("real-lock");
    std::fs::write(&real_lock, b"").unwrap();
    std::os::unix::fs::symlink(&real_lock, &lock).unwrap();
    assert!(matches!(
        store.add("Third".into(), "https://third.test".into(), secret(), None),
        Err(ApiError::Storage)
    ));
    // A hardlinked `lock` sidecar (nlink != 1) is rejected so chmod can
    // never reach an inode shared under another name. The mode is set
    // loose EXPLICITLY: if chmod ran before the nlink check, the save
    // would still fail with Storage yet silently tighten the shared
    // inode — the alias assertion below proves it did not.
    std::fs::remove_file(&lock).unwrap();
    std::fs::write(&lock, b"").unwrap();
    std::fs::hard_link(&lock, dir.path().join("lock-alias")).unwrap();
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(matches!(
        store.add("Third".into(), "https://third.test".into(), secret(), None),
        Err(ApiError::Storage)
    ));
    assert_eq!(mode(&dir.path().join("lock-alias")), 0o644);
}

#[test]
fn removing_the_last_desktop_rewrites_schema6_as_schema5() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("connections.toml");
    let store = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    store
        .add("Host".into(), "https://host.test".into(), secret(), None)
        .unwrap();
    let screen = store
        .save_desktop(
            None,
            None,
            "Screen".into(),
            "https://screen.test/mcp".into(),
            Some(secret()),
        )
        .unwrap();
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .contains("schema_version = 6"));
    // Emptying the desktops set canonicalizes back to schema 5 — the
    // `desktops` key disappears entirely rather than lingering empty.
    store.delete_desktop(&screen.id, screen.revision).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("schema_version = 5"));
    assert!(!text.contains("desktops"));
    let reopened = HostStore::load(path, Arc::new(FixtureCipher)).unwrap();
    assert!(reopened.desktops().unwrap().is_empty());
    assert_eq!(reopened.list().unwrap().len(), 1);
}

#[tokio::test]
async fn native_wss_large_history_replay_waits_for_renderer_without_losing_bytes() {
    large_output_waits_for_renderer(true).await;
}
#[tokio::test]
async fn native_wss_live_resume_burst_waits_for_renderer_without_losing_bytes() {
    large_output_waits_for_renderer(false).await;
}
async fn large_output_waits_for_renderer(historic: bool) {
    use super::session::SessionHandle;
    use tokio_tungstenite::tungstenite::Message;
    let identity = tls_identity("127.0.0.1", false);
    let ca = identity.ca_der.clone();
    let chunk = vec![b'x'; 64 * 1024];
    let total = chunk.len() * 64;
    let mut messages = vec![wss_notice(if historic { total as u64 } else { 0 })];
    messages.extend((0..64).map(|_| Message::Binary(chunk.clone())));
    let (origin, task) = wss_fixture(identity, messages, 0).await;
    let handle = SessionHandle::tls_fixture_attach(tls_snapshot(origin), wss_grant(), 0, 1, &ca)
        .await
        .unwrap();
    // The WebView is not mounted yet. Replay must wait instead of ending.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    handle.write(b"explicit-live-input").unwrap();
    let mut received = 0;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while received < total {
            let batch = handle.poll().unwrap();
            assert!(
                batch.ended.is_none(),
                "history replay ended: {:?}",
                batch.ended
            );
            for event in batch.events {
                if let super::session::OutputEvent::Bytes {
                    bytes,
                    start,
                    end,
                    historical,
                } = event
                {
                    assert_eq!(historical, historic);
                    assert_eq!(start, received as u64);
                    assert!(bytes.iter().all(|b| *b == b'x'));
                    received += bytes.len();
                    assert_eq!(end, received as u64);
                }
            }
            if batch.batch_id != 0 {
                handle.ack(batch.batch_id, batch.local_generation).unwrap();
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("bounded replay must finish");
    assert_eq!(received, total);
    assert_eq!(handle.rendered_cursor().unwrap(), total as u64);
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    handle.shutdown().await;
    let input = task.await.unwrap();
    let sent: Vec<_> = input
        .iter()
        .filter_map(|m| {
            if let Message::Binary(b) = m {
                Some(b.as_slice())
            } else {
                None
            }
        })
        .collect();
    assert_eq!(
        sent,
        vec![b"explicit-live-input".as_slice()],
        "only current explicit input may be sent while output is paused"
    );
}

#[test]
fn host_edits_preserve_valid_schema6_desktops_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("connections.toml");
    let store = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    let host = store
        .add(
            "Existing".into(),
            "https://example.test/".into(),
            secret(),
            None,
        )
        .unwrap();
    let desktop = store
        .save_desktop(
            None,
            None,
            "Saved".into(),
            "https://desktop.test/mcp".into(),
            Some(secret()),
        )
        .unwrap();
    let saved: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(saved["schema_version"].as_integer(), Some(6));
    let desktops = saved["desktops"].clone();
    let edited = store
        .update(
            &host.id,
            host.revision,
            "Renamed".into(),
            host.base_url.clone(),
            None,
            None,
        )
        .unwrap();
    let added = store
        .add(
            "Second".into(),
            "https://second.test/".into(),
            secret(),
            None,
        )
        .unwrap();
    store.delete(&edited.id, edited.revision).unwrap();
    store.delete(&added.id, added.revision).unwrap();
    let saved: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(saved["schema_version"].as_integer(), Some(6));
    assert_eq!(saved["desktops"], desktops);
    let reloaded = HostStore::load(path, Arc::new(FixtureCipher)).unwrap();
    assert!(reloaded.list().unwrap().is_empty());
    assert_eq!(reloaded.desktops().unwrap(), vec![desktop.clone()]);
    assert_eq!(
        reloaded.desktop(&desktop.id).unwrap().token.expose(),
        secret().expose()
    );
}

#[test]
fn standalone_desktop_rejects_plaintext_or_malformed_schema6_records() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("connections.toml");
    std::fs::write(&path, "schema_version = 6\nconnections = []\n[[desktops]]\nid = 'broken'\ntoken = 'must-not-be-accepted'\n").unwrap();
    assert!(
        matches!(
            HostStore::load(path, Arc::new(FixtureCipher)),
            Err(ApiError::Protocol)
        ),
        "load must fail fast on unvalidated plaintext/unknown schema-6 records"
    );
}

#[test]
fn corrupt_desktop_ciphertext_fails_load() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("connections.toml");
    let store = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    store
        .save_desktop(
            None,
            None,
            "Screen".into(),
            "https://screen.test/mcp".into(),
            Some(secret()),
        )
        .unwrap();
    drop(store);
    // Flip one ciphertext byte: the sealed token no longer authenticates
    // under its credential context, so startup must refuse the catalog.
    let mut document: toml::Value =
        toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let ciphertext = document["desktops"][0]["token_ciphertext"]
        .as_array_mut()
        .unwrap();
    let first = ciphertext[0].as_integer().unwrap();
    ciphertext[0] = toml::Value::Integer(first ^ 1);
    std::fs::write(&path, toml::to_string(&document).unwrap()).unwrap();
    assert!(HostStore::load(path, Arc::new(FixtureCipher)).is_err());
}

#[test]
fn persist_io_failure_reports_storage_not_state_changed() {
    let dir = tempfile::tempdir().unwrap();
    // A missing parent directory makes the atomic temp-file create fail
    // deterministically for every runner (unlike permission bits, which
    // privileged runners bypass) — an OS error that must surface as
    // Storage rather than StateChanged.
    let path = dir.path().join("missing").join("connections.toml");
    let store = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    let result = store.add(
        "Fixture".into(),
        "https://example.test/".into(),
        secret(),
        None,
    );
    assert!(matches!(result, Err(ApiError::Storage)));
    assert!(!path.exists());
}

#[test]
fn standalone_desktop_roundtrip_backup_and_host_mutations_are_independent() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("connections.toml");
    let store = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    let host = store
        .add(
            "Host".into(),
            "https://host.example/".into(),
            secret(),
            None,
        )
        .unwrap();
    let original = std::fs::read(&path).unwrap();
    let desktop = store
        .save_desktop(
            None,
            None,
            "Screen A".into(),
            "http://127.0.0.1:8765/mcp".into(),
            Some(Secret::new("desktop-private-token".into()).unwrap()),
        )
        .unwrap();
    assert_eq!(
        std::fs::read(super::profiles::backup_path(&path)).unwrap(),
        original
    );
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(raw.contains("schema_version = 6"));
    assert!(!raw.contains("desktop-private-token"));
    assert_eq!(
        store.snapshot(&host.id).unwrap().credential.expose(),
        secret().expose()
    );
    let updated = store
        .save_desktop(
            Some(&desktop.id),
            Some(desktop.revision),
            "Renamed".into(),
            desktop.mcp_url.clone(),
            None,
        )
        .unwrap();
    assert_eq!(updated.revision, 2);
    assert_eq!(
        store.desktop(&updated.id).unwrap().token.expose(),
        "desktop-private-token"
    );
    assert!(store
        .save_desktop(
            Some(&updated.id),
            Some(1),
            "Stale".into(),
            updated.mcp_url.clone(),
            None
        )
        .is_err());
    assert!(store
        .save_desktop(
            Some(&updated.id),
            Some(2),
            "Changed URL".into(),
            "http://127.0.0.1:9999/mcp".into(),
            None
        )
        .is_err());
    store.delete(&host.id, host.revision).unwrap();
    drop(store);
    let store = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    assert_eq!(store.desktops().unwrap(), [updated.clone()]);
    assert_eq!(
        store.desktop(&updated.id).unwrap().token.expose(),
        "desktop-private-token"
    );
    assert!(store.list().unwrap().is_empty());
    store.delete_desktop(&updated.id, updated.revision).unwrap();
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .contains("schema_version = 5"));
    assert_eq!(
        std::fs::read(super::profiles::backup_path(&path)).unwrap(),
        original
    );
}

#[test]
fn standalone_desktop_token_context_and_host_import_preserve_the_catalog() {
    use super::profiles::{ImportAction, ImportSelection};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("connections.toml");
    let store = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    let desktop = store
        .save_desktop(
            None,
            None,
            "Screen".into(),
            "http://localhost:9876/mcp".into(),
            Some(secret()),
        )
        .unwrap();
    let preview = store
        .preview_import(super::transfer::Payload {
            desktops: Vec::new(),
            entries: vec![super::transfer::Entry {
                name: "Imported host".into(),
                origin: "https://import.example/".into(),
                metadata: Default::default(),
                credential: Some(secret()),
            }],
        })
        .unwrap();
    let key = preview.entries[0].key.clone();
    store
        .apply_import(
            preview,
            vec![ImportSelection {
                key,
                action: ImportAction::Add,
                credential: None,
            }],
        )
        .unwrap();
    assert_eq!(store.desktops().unwrap(), [desktop.clone()]);
    assert_eq!(
        store.desktop(&desktop.id).unwrap().token.expose(),
        secret().expose()
    );
    drop(store);
    let mut document: toml::Value =
        toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    document["desktops"][0]["revision"] = toml::Value::Integer(2);
    std::fs::write(&path, toml::to_string(&document).unwrap()).unwrap();
    // The revision is part of the token's credential context: tampering
    // breaks unsealing, so the fail-fast load refuses the whole catalog
    // while leaving the on-disk Hosts untouched.
    assert!(HostStore::load(path.clone(), Arc::new(FixtureCipher)).is_err());
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .contains("import.example"));
}

#[test]
fn connection_display_name_accepts_chinese_and_bounds_characters() {
    let mut metadata: crate::model::ConnectionMetadata =
        serde_json::from_value(serde_json::json!({
            "category": "agent", "display_name": "開發助手"
        }))
        .expect("Chinese display names must be accepted independently of CLI commands");
    metadata.normalize_and_validate().unwrap();
    let mut long: crate::model::ConnectionMetadata = serde_json::from_value(serde_json::json!({
        "category": "agent", "display_name": "字".repeat(21)
    }))
    .unwrap();
    assert!(long.normalize_and_validate().is_err());
    let mut boundary: crate::model::ConnectionMetadata =
        serde_json::from_value(serde_json::json!({
            "category": "agent", "display_name": "字".repeat(20)
        }))
        .unwrap();
    boundary.normalize_and_validate().unwrap();
}

#[test]
fn host_metadata_write_rejects_control_characters_in_display_name() {
    use crate::model::ConnectionMetadata;
    let dir = tempfile::tempdir().unwrap();
    let store =
        HostStore::load(dir.path().join("connections.toml"), Arc::new(FixtureCipher)).unwrap();
    // Control characters must be rejected on the RAW value — trimming
    // would otherwise silently strip them ("Agent\n" -> "Agent").
    for bad in ["Agent\n", "\tDesk", "Bad\u{7}Name"] {
        let metadata = ConnectionMetadata {
            display_name: Some(bad.into()),
            ..Default::default()
        };
        assert!(
            store
                .add(
                    "H".into(),
                    "https://h.example/".into(),
                    secret(),
                    Some(metadata),
                )
                .is_err(),
            "add accepted control characters: {bad:?}"
        );
    }
    let host = store
        .add("H".into(), "https://h.example/".into(), secret(), None)
        .unwrap();
    for bad in ["Agent\n", "\tDesk"] {
        let metadata = ConnectionMetadata {
            display_name: Some(bad.into()),
            ..Default::default()
        };
        assert!(
            store
                .update(
                    &host.id,
                    host.revision,
                    "H".into(),
                    host.base_url.clone(),
                    None,
                    Some(metadata),
                )
                .is_err(),
            "update accepted control characters: {bad:?}"
        );
    }
    // Ordinary surrounding whitespace still trims and is accepted.
    let padded = ConnectionMetadata {
        display_name: Some(" Agent ".into()),
        ..Default::default()
    };
    let updated = store
        .update(
            &host.id,
            host.revision,
            "H".into(),
            host.base_url.clone(),
            None,
            Some(padded),
        )
        .unwrap();
    assert_eq!(
        updated.metadata.as_ref().unwrap().display_name.as_deref(),
        Some("Agent")
    );
}

#[test]
fn persisted_padded_display_name_is_rejected_on_load() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("connections.toml");
    // 1 visible char + 20 trailing spaces = 21 raw chars. Normalization
    // is a write-path concern; the retained on-disk value must still
    // satisfy the 20-char bound when the store loads it.
    let padded = format!("x{}", " ".repeat(20));
    std::fs::write(
        &path,
        format!(
            "schema_version = 5\n[[connections]]\nid = \"3f6b1c2e-8a4d-4e5f-9b7c-0d1e2f3a4b5c\"\nrevision = 1\nname = \"Host\"\nopenab_pty_url = \"https://host.example/\"\ncategory = \"host\"\ndisplay_name = \"{padded}\"\n"
        ),
    )
    .unwrap();
    assert!(HostStore::load(path.clone(), Arc::new(FixtureCipher)).is_err());
    // The same value trimmed to the bound loads normally.
    std::fs::write(
        &path,
        "schema_version = 5\n[[connections]]\nid = \"3f6b1c2e-8a4d-4e5f-9b7c-0d1e2f3a4b5c\"\nrevision = 1\nname = \"Host\"\nopenab_pty_url = \"https://host.example/\"\ncategory = \"host\"\ndisplay_name = \"x\"\n",
    )
    .unwrap();
    let store = HostStore::load(path, Arc::new(FixtureCipher)).unwrap();
    assert_eq!(store.list().unwrap().len(), 1);
}

#[test]
fn desktop_noncanonical_uuid_spelling_fails_load() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("connections.toml");
    // Seal a VALID token against the uppercase spelling so the credential
    // itself authenticates: only the canonical-UUID check can reject it.
    // The uppercase spelling is not the canonical form `Uuid::to_string`
    // produces; since the id is credential-AAD material, load rejects it
    // instead of silently keeping an unreadable spelling on disk.
    let id = "3F6B1C2E-8A4D-4E5F-9B7C-0D1E2F3A4B5C";
    let token = FixtureCipher
        .seal(
            &secret(),
            &CredentialContext {
                schema: 2,
                host_id: format!("instance-mcp:{id}"),
                origin: "https://desk.example/mcp".into(),
                revision: 1,
            },
        )
        .unwrap();
    let ciphertext = token
        .iter()
        .map(u8::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    std::fs::write(
        &path,
        format!(
            "schema_version = 6\nconnections = []\n[[desktops]]\nid = \"{id}\"\nrevision = 1\nname = \"Desk\"\nmcp_url = \"https://desk.example/mcp\"\ntoken_ciphertext = [{ciphertext}]\n"
        ),
    )
    .unwrap();
    assert!(matches!(
        HostStore::load(path, Arc::new(FixtureCipher)),
        Err(ApiError::Protocol)
    ));
}

#[test]
fn connection_order_is_persistent_bounded_and_keeps_credentials() {
    use crate::model::{Category, ConnectionKind, ConnectionMetadata};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("connections.toml");
    let store = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    let a = store
        .add(
            "A".into(),
            "https://a.test".into(),
            secret(),
            Some(ConnectionMetadata {
                category: Category::Agent,
                ..Default::default()
            }),
        )
        .unwrap();
    let h = store
        .add("Host".into(), "https://h.test".into(), secret(), None)
        .unwrap();
    let b = store
        .add(
            "B".into(),
            "https://b.test".into(),
            secret(),
            Some(ConnectionMetadata {
                category: Category::Agent,
                ..Default::default()
            }),
        )
        .unwrap();
    let before = [a.id.clone(), b.id.clone()];
    let after = [b.id.clone(), a.id.clone()];
    store
        .reorder_connections(ConnectionKind::Agent, &before, &after)
        .expect("same-kind order must save");
    assert_eq!(store.list().unwrap(), vec![b.clone(), h.clone(), a.clone()]);
    assert_eq!(
        store.snapshot(&a.id).unwrap().credential.expose(),
        secret().expose()
    );
    let loaded = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    assert_eq!(
        loaded.list().unwrap(),
        vec![b.clone(), h.clone(), a.clone()]
    );
    assert!(store
        .reorder_connections(ConnectionKind::Agent, &before, &after)
        .is_err());
    for invalid in [
        vec![a.id.clone(), h.id.clone()],
        vec![a.id.clone()],
        vec![a.id.clone(), a.id.clone()],
    ] {
        assert!(store
            .reorder_connections(ConnectionKind::Agent, &after, &invalid)
            .is_err());
    }
    assert_eq!(store.list().unwrap(), vec![b, h, a]);
}

#[test]
fn connection_alias_roundtrip_defaults_and_transfer_order() {
    use super::profiles::{ExportSelection, ImportAction, ImportSelection, TransferKind};
    use crate::model::ConnectionMetadata;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("connections.toml");
    let store = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    let a = store
        .add(
            "A".into(),
            "https://a.test".into(),
            secret(),
            Some(ConnectionMetadata {
                display_name: Some("  開發助手  ".into()),
                ..Default::default()
            }),
        )
        .unwrap();
    assert_eq!(
        a.metadata.as_ref().unwrap().display_name.as_deref(),
        Some("開發助手")
    );
    let b = store
        .add("B".into(), "https://b.test".into(), secret(), None)
        .unwrap();
    let reloaded = HostStore::load(path, Arc::new(FixtureCipher)).unwrap();
    assert_eq!(reloaded.list().unwrap(), vec![a.clone(), b.clone()]);
    let payload = store
        .export_snapshot(
            &[
                ExportSelection {
                    kind: TransferKind::Host,
                    id: b.id.clone(),
                    expected_revision: b.revision,
                },
                ExportSelection {
                    kind: TransferKind::Host,
                    id: a.id.clone(),
                    expected_revision: a.revision,
                },
            ],
            true,
        )
        .unwrap();
    assert_eq!(
        payload
            .entries
            .iter()
            .map(|e| e.name.as_str())
            .collect::<Vec<_>>(),
        vec!["A", "B"]
    );
    let other = HostStore::load(dir.path().join("other.toml"), Arc::new(FixtureCipher)).unwrap();
    let preview = other.preview_import(payload).unwrap();
    let choices = preview
        .entries
        .iter()
        .map(|e| ImportSelection {
            key: e.key.clone(),
            action: ImportAction::Add,
            credential: None,
        })
        .collect();
    other.apply_import(preview, choices).unwrap();
    assert_eq!(
        other
            .list()
            .unwrap()
            .iter()
            .map(|p| p.name.as_str())
            .collect::<Vec<_>>(),
        vec!["A", "B"]
    );
    assert_eq!(
        other.list().unwrap()[0]
            .metadata
            .as_ref()
            .unwrap()
            .display_name
            .as_deref(),
        Some("開發助手")
    );
    let cleared = store
        .update(
            &a.id,
            a.revision,
            a.name.clone(),
            a.base_url.clone(),
            None,
            Some(ConnectionMetadata {
                display_name: Some("   ".into()),
                ..Default::default()
            }),
        )
        .unwrap();
    assert!(cleared.metadata.unwrap().display_name.is_none());
}

#[test]
fn screen_order_preserves_tokens_and_export_order() {
    use super::profiles::{ExportSelection, TransferKind};
    use crate::model::ConnectionKind;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("connections.toml");
    let store = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    let host = store
        .add("Host".into(), "https://host.test".into(), secret(), None)
        .unwrap();
    let a = store
        .save_desktop(
            None,
            None,
            "A".into(),
            "https://screen-a.test/mcp".into(),
            Some(secret()),
        )
        .unwrap();
    let b = store
        .save_desktop(
            None,
            None,
            "B".into(),
            "https://screen-b.test/mcp".into(),
            Some(secret()),
        )
        .unwrap();
    let before = [a.id.clone(), b.id.clone()];
    let after = [b.id.clone(), a.id.clone()];
    store
        .reorder_connections(ConnectionKind::Screen, &before, &after)
        .unwrap();
    assert_eq!(store.list().unwrap(), vec![host]);
    assert_eq!(store.desktops().unwrap(), vec![b.clone(), a.clone()]);
    assert_eq!(
        store.desktop(&a.id).unwrap().token.expose(),
        secret().expose()
    );
    let loaded = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    assert_eq!(loaded.desktops().unwrap(), vec![b.clone(), a.clone()]);
    let payload = store
        .export_snapshot(
            &[
                ExportSelection {
                    kind: TransferKind::Screen,
                    id: a.id.clone(),
                    expected_revision: a.revision,
                },
                ExportSelection {
                    kind: TransferKind::Screen,
                    id: b.id.clone(),
                    expected_revision: b.revision,
                },
            ],
            true,
        )
        .unwrap();
    assert_eq!(
        payload
            .desktops
            .iter()
            .map(|d| d.name.as_str())
            .collect::<Vec<_>>(),
        vec!["B", "A"]
    );
    assert!(store
        .reorder_connections(ConnectionKind::Screen, &before, &after)
        .is_err());
    std::fs::write(path, "connections = []").unwrap();
    assert!(store
        .reorder_connections(ConnectionKind::Screen, &after, &before)
        .is_err());
}

#[test]
fn rejected_first_screen_import_never_consumes_the_desktop_backup() {
    use super::profiles::{ImportAction, ImportSelection};
    use super::transfer::{Payload, ScreenEntry};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("connections.toml");
    let store = HostStore::load(path.clone(), Arc::new(OversizeCipher)).unwrap();
    store
        .add("Host".into(), "https://host.test".into(), secret(), None)
        .unwrap();
    let before = std::fs::read(&path).unwrap();
    // Enough sealed tokens to push the fully validated catalog over
    // MAX_FILE, so save() must fail with Capacity.
    let payload = Payload {
        entries: Vec::new(),
        desktops: (0..40)
            .map(|i| ScreenEntry {
                name: format!("S{i}"),
                mcp_url: format!("https://screen-{i}.test/mcp"),
                token: Some(secret()),
            })
            .collect(),
    };
    let preview = store.preview_import(payload).unwrap();
    let choices: Vec<_> = preview
        .entries
        .iter()
        .map(|e| ImportSelection {
            key: e.key.clone(),
            action: ImportAction::Add,
            credential: None,
        })
        .collect();
    assert!(matches!(
        store.apply_import(preview, choices),
        Err(ApiError::Capacity)
    ));
    // A rejected import leaves the catalog AND the one-time migration
    // backup untouched, so a later valid import can still snapshot it.
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(!super::profiles::backup_path(&path).exists());
    assert!(store.desktops().unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn symlinked_catalog_path_reports_storage_not_state_changed() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("real.toml");
    std::fs::write(&target, "connections = []").unwrap();
    let link = dir.path().join("link.toml");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    // A symlinked catalog path is an OS-level hazard → Storage, matching
    // the Windows reparse-point classification, never StateChanged.
    assert!(matches!(
        HostStore::load(link, Arc::new(FixtureCipher)),
        Err(ApiError::Storage)
    ));
}

#[test]
fn failed_migration_persist_rolls_back_the_desktop_backup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("connections.toml");
    let store = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    store
        .add("Host".into(), "https://host.test".into(), secret(), None)
        .unwrap();
    let before = std::fs::read(&path).unwrap();
    let backup = super::profiles::backup_path(&path);
    // One-shot persist fault: the catalog write fails AFTER the backup
    // was staged, so save() must roll the snapshot back.
    store.arm_persist_fault(|| -> Result<(), ApiError> { Err(ApiError::Storage) });
    assert!(matches!(
        store.save_desktop(
            None,
            None,
            "Screen".into(),
            "https://screen.test/mcp".into(),
            Some(secret())
        ),
        Err(ApiError::Storage)
    ));
    assert!(!backup.exists());
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(store.desktops().unwrap().is_empty());
    // Retrying without the fault migrates normally and publishes the
    // backup with the ORIGINAL pre-desktop bytes.
    store
        .save_desktop(
            None,
            None,
            "Screen".into(),
            "https://screen.test/mcp".into(),
            Some(secret()),
        )
        .unwrap();
    assert_eq!(std::fs::read(&backup).unwrap(), before);
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .contains("schema_version = 6"));
}

#[test]
fn backup_survives_when_persist_fails_state_changed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("connections.toml");
    let store = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    store
        .add("Host".into(), "https://host.test".into(), secret(), None)
        .unwrap();
    let before = std::fs::read(&path).unwrap();
    let backup = super::profiles::backup_path(&path);
    // Simulate a non-cooperating writer landing between the backup
    // snapshot and the catalog persist: the fingerprint check inside
    // persist_bytes then fails with StateChanged, which must NOT roll
    // back the backup — the drift may be another instance's migration.
    let drifted = [before.as_slice(), b"\n# external edit\n"].concat();
    let fault_path = path.clone();
    let fault_bytes = drifted.clone();
    store.arm_persist_fault(move || {
        std::fs::write(&fault_path, &fault_bytes).unwrap();
        Ok(())
    });
    let result = store.save_desktop(
        None,
        None,
        "Screen".into(),
        "https://screen.test/mcp".into(),
        Some(secret()),
    );
    assert!(matches!(result, Err(ApiError::StateChanged)));
    assert!(backup.exists());
    assert_eq!(std::fs::read(&backup).unwrap(), before);
    assert_eq!(std::fs::read(&path).unwrap(), drifted);
}

#[test]
fn stale_instance_cannot_touch_the_migration_backup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("connections.toml");
    let stale = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    stale
        .add("Host".into(), "https://host.test".into(), secret(), None)
        .unwrap();
    let before = std::fs::read(&path).unwrap();
    let backup = super::profiles::backup_path(&path);
    // A second instance loaded from the same pre-migration bytes commits
    // the schema-6 migration first; the stale instance must fail before
    // touching the backup the committed migration relies on.
    let fresh = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    fresh
        .save_desktop(
            None,
            None,
            "Screen".into(),
            "https://screen.test/mcp".into(),
            Some(secret()),
        )
        .unwrap();
    assert!(matches!(
        stale.save_desktop(
            None,
            None,
            "Other".into(),
            "https://other.test/mcp".into(),
            Some(secret()),
        ),
        Err(ApiError::StateChanged)
    ));
    assert_eq!(std::fs::read(&backup).unwrap(), before);
    let document: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(document["schema_version"].as_integer(), Some(6));
    assert_eq!(document["desktops"].as_array().unwrap().len(), 1);
}

#[test]
fn migration_keeps_an_existing_backup_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("connections.toml");
    let store = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    store
        .add("Host".into(), "https://host.test".into(), secret(), None)
        .unwrap();
    let backup = super::profiles::backup_path(&path);
    // A leftover snapshot from an interrupted earlier attempt holds
    // bytes that no longer match the catalog. First writer wins: a
    // valid private backup is kept verbatim, never republished.
    std::fs::write(&backup, "connections = []\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&backup, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    // The catalog is still schema-5 but was edited since the snapshot.
    store
        .add(
            "Second".into(),
            "https://second.test".into(),
            secret(),
            None,
        )
        .unwrap();
    store
        .save_desktop(
            None,
            None,
            "Screen".into(),
            "https://screen.test/mcp".into(),
            Some(secret()),
        )
        .unwrap();
    assert_eq!(
        std::fs::read(&backup).unwrap(),
        b"connections = []\n".as_slice()
    );
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .contains("schema_version = 6"));
}

#[test]
fn remigration_after_removing_all_desktops_keeps_the_original_backup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("connections.toml");
    let store = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    store
        .add("Host".into(), "https://host.test".into(), secret(), None)
        .unwrap();
    let backup = super::profiles::backup_path(&path);
    let desktop = store
        .save_desktop(
            None,
            None,
            "Screen".into(),
            "https://screen.test/mcp".into(),
            Some(secret()),
        )
        .unwrap();
    let original = std::fs::read(&backup).unwrap();
    // Removing the last desktop returns the catalog to schema 5, then
    // an unrelated host-side change moves the catalog bytes forward —
    // the backup must still hold the ORIGINAL pre-desktop snapshot.
    store.delete_desktop(&desktop.id, desktop.revision).unwrap();
    store.set_development_mode(true).unwrap();
    assert!(!std::fs::read_to_string(&path)
        .unwrap()
        .contains("schema_version = 6"));
    assert_ne!(
        std::fs::read(&backup).unwrap(),
        std::fs::read(&path).unwrap()
    );
    store
        .save_desktop(
            None,
            None,
            "Other".into(),
            "https://other.test/mcp".into(),
            Some(secret()),
        )
        .unwrap();
    assert_eq!(std::fs::read(&backup).unwrap(), original);
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .contains("schema_version = 6"));
}

#[test]
fn custom_catalog_name_gets_its_own_backup_and_shared_lock() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("custom.toml");
    let store = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    store
        .add("Host".into(), "https://host.test".into(), secret(), None)
        .unwrap();
    store
        .save_desktop(
            None,
            None,
            "Screen".into(),
            "https://screen.test/mcp".into(),
            Some(secret()),
        )
        .unwrap();
    // The snapshot is a flat derived sibling; the writer lock is the
    // shared per-directory `.art-term-lock/` — catalog names no longer
    // appear in sidecar paths at all.
    assert!(dir.path().join("custom.pre-desktops.toml").exists());
    assert!(dir.path().join(".art-term-lock").join("lock").exists());
    assert!(!dir.path().join("custom.toml.art-term-lock").exists());
}

#[test]
fn backup_path_maps_catalog_names_without_lossy_collisions() {
    // backup_path = flat <stem>.pre-desktops<.ext> sibling under the
    // canonical parent. Inputs use the ORDINARY tempdir path (not its
    // canonicalize() result, which is verbatim \\?\ on Windows and
    // would skip Win32 normalization); expectations use the canonical
    // base because catalog_identity canonicalizes the parent.
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let map = |name: &str| super::profiles::backup_path(&dir.path().join(name));
    assert_eq!(
        map("connections.toml"),
        base.join("connections.pre-desktops.toml")
    );
    assert_eq!(map("custom.toml"), base.join("custom.pre-desktops.toml"));
    assert_eq!(map("foo"), base.join("foo.pre-desktops"));
    // Trailing-dot catalogs: the empty extension keeps its separator on
    // unix. Win32 normalization trims the dot first, so `name.` -> `name`
    // and `a.b.` -> `a.b` (stem `a`, ext `b`) on Windows.
    #[cfg(unix)]
    {
        assert_eq!(map("name."), base.join("name.pre-desktops."));
        assert_eq!(map("a.b."), base.join("a.b.pre-desktops."));
    }
    #[cfg(windows)]
    {
        assert_eq!(map("name."), base.join("name.pre-desktops"));
        assert_eq!(map("a.b."), base.join("a.pre-desktops.b"));
        // A verbatim \\?\ input preserves the trailing dot literally —
        // it is a genuinely different file, so no normalization.
        let verbatim = base.join("trail.");
        assert_eq!(
            super::profiles::backup_path(&verbatim),
            base.join("trail.pre-desktops.")
        );
    }
    assert_eq!(
        map("archive.tar.gz"),
        base.join("archive.tar.pre-desktops.gz")
    );
    assert_eq!(map(".hidden"), base.join(".hidden.pre-desktops"));
}

#[cfg(unix)]
#[test]
fn catalogs_differing_only_by_trailing_dot_get_distinct_backups() {
    let dir = tempfile::tempdir().unwrap();
    // `foo` and `foo.` are distinct catalogs (Windows cannot represent
    // the trailing-dot name, so this is unix-only) and must not share
    // one snapshot.
    for (name, url) in [("foo", "https://a.test"), ("foo.", "https://b.test")] {
        let store = HostStore::load(dir.path().join(name), Arc::new(FixtureCipher)).unwrap();
        store
            .add("Host".into(), url.into(), secret(), None)
            .unwrap();
        store
            .save_desktop(
                None,
                None,
                "Screen".into(),
                "https://screen.test/mcp".into(),
                Some(secret()),
            )
            .unwrap();
    }
    let plain = std::fs::read(dir.path().join("foo.pre-desktops")).unwrap();
    let dotted = std::fs::read(dir.path().join("foo.pre-desktops.")).unwrap();
    assert!(String::from_utf8(plain.clone())
        .unwrap()
        .contains("https://a.test"));
    assert!(String::from_utf8(dotted.clone())
        .unwrap()
        .contains("https://b.test"));
    assert_ne!(plain, dotted);
}

#[cfg(unix)]
#[test]
fn non_utf8_catalog_name_gets_a_distinct_backup() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir().unwrap();
    // Two names that `to_string_lossy` would collapse onto the same
    // replacement bytes must still produce different backups.
    let first = dir.path().join(std::ffi::OsStr::from_bytes(b"a\xff.toml"));
    let second = dir.path().join(std::ffi::OsStr::from_bytes(b"a\xfe.toml"));
    let store = HostStore::load(first, Arc::new(FixtureCipher)).unwrap();
    store
        .add("Host".into(), "https://host.test".into(), secret(), None)
        .unwrap();
    store
        .save_desktop(
            None,
            None,
            "Screen".into(),
            "https://screen.test/mcp".into(),
            Some(secret()),
        )
        .unwrap();
    let backup = dir
        .path()
        .join(std::ffi::OsStr::from_bytes(b"a\xff.pre-desktops.toml"));
    assert!(backup.exists());
    assert!(!dir
        .path()
        .join(std::ffi::OsStr::from_bytes(b"a\xfe.pre-desktops.toml"))
        .exists());
    // A second catalog whose lossy rendering collides must not share it.
    let other = HostStore::load(second, Arc::new(FixtureCipher)).unwrap();
    other
        .add("Host".into(), "https://other.test".into(), secret(), None)
        .unwrap();
    other
        .save_desktop(
            None,
            None,
            "Screen".into(),
            "https://screen.test/mcp".into(),
            Some(secret()),
        )
        .unwrap();
    assert!(dir
        .path()
        .join(std::ffi::OsStr::from_bytes(b"a\xfe.pre-desktops.toml"))
        .exists());
}

#[test]
fn writer_lock_serializes_concurrent_saves() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("connections.toml");
    let store = Arc::new(HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap());
    store
        .add("Host".into(), "https://host.test".into(), secret(), None)
        .unwrap();
    let lock_path = dir.path().join(".art-term-lock").join("lock");
    assert!(lock_path.exists());
    // Hold the advisory lock on a raw fd; any save on this catalog must
    // wait for it because `save` holds the lock through persist.
    let blocker = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    blocker.lock().unwrap();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<bool>();
    let worker = store.clone();
    let handle = std::thread::spawn(move || {
        // Signal immediately before entering `save`; the worker then
        // blocks inside `writer_lock` until the blocker releases.
        let _ = ready_tx.send(());
        let result = worker.add(
            "Blocked".into(),
            "https://blocked.test".into(),
            secret(),
            None,
        );
        let _ = done_tx.send(result.is_ok());
    });
    // Wait until the worker is inside (or about to enter) `save`, then
    // prove it cannot complete while the raw flock is held — `done`
    // stays unsent no matter how the scheduler interleaves.
    ready_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    assert!(done_rx
        .recv_timeout(std::time::Duration::from_millis(300))
        .is_err());
    blocker.unlock().unwrap();
    assert!(done_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .unwrap());
    handle.join().unwrap();
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .contains("blocked.test"));
}

#[test]
fn sibling_catalogs_share_the_same_writer_lock() {
    let dir = tempfile::tempdir().unwrap();
    // Two DIFFERENT catalogs in the same directory must contend on the
    // same `.art-term-lock/lock` — the lock is per parent directory,
    // not per catalog.
    let store_a = HostStore::load(dir.path().join("a.toml"), Arc::new(FixtureCipher)).unwrap();
    let store_b =
        Arc::new(HostStore::load(dir.path().join("b.toml"), Arc::new(FixtureCipher)).unwrap());
    store_a
        .add("Host".into(), "https://a.test".into(), secret(), None)
        .unwrap();
    store_b
        .add("Host".into(), "https://b.test".into(), secret(), None)
        .unwrap();
    let lock_path = dir.path().join(".art-term-lock").join("lock");
    assert!(lock_path.exists());
    // Hold the advisory lock on a raw fd; catalog B's save must wait
    // even though catalog A is not involved in this save at all.
    let blocker = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    blocker.lock().unwrap();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<bool>();
    let worker = store_b.clone();
    let handle = std::thread::spawn(move || {
        let _ = ready_tx.send(());
        let result = worker.add(
            "Blocked".into(),
            "https://blocked.test".into(),
            secret(),
            None,
        );
        let _ = done_tx.send(result.is_ok());
    });
    ready_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    assert!(done_rx
        .recv_timeout(std::time::Duration::from_millis(300))
        .is_err());
    blocker.unlock().unwrap();
    assert!(done_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .unwrap());
    handle.join().unwrap();
    assert!(std::fs::read_to_string(dir.path().join("b.toml"))
        .unwrap()
        .contains("blocked.test"));
}

#[test]
fn writer_lock_is_held_while_persist_runs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("connections.toml");
    let store = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    store
        .add("Host".into(), "https://host.test".into(), secret(), None)
        .unwrap();
    // Deterministic proof that the flock covers the persist itself:
    // the armed fault runs INSIDE persist_bytes while save() holds the
    // writer lock, so an independent fd on the sidecar must fail
    // try_lock there. try_lock never blocks, so this cannot deadlock
    // even though the fault also runs under the state mutex.
    let lock_path = dir.path().join(".art-term-lock").join("lock");
    let fault_path = lock_path.clone();
    let (tx, rx) = std::sync::mpsc::channel::<bool>();
    store.arm_persist_fault(move || {
        let sidecar = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&fault_path)
            .unwrap();
        // WouldBlock = held by save() as required; acquiring the lock
        // here (Ok) or any other error is a failure.
        let _ = tx.send(matches!(
            sidecar.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        Ok(())
    });
    store
        .save_desktop(
            None,
            None,
            "Screen".into(),
            "https://screen.test/mcp".into(),
            Some(secret()),
        )
        .unwrap();
    assert!(rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap());
    assert!(lock_path.exists());
}

#[cfg(unix)]
#[test]
fn lock_and_backup_namespaces_never_collide() {
    let dir = tempfile::tempdir().unwrap();
    // Flat backup names derive from each catalog's own file name while
    // the writer lock is ONE shared `.art-term-lock/` per directory —
    // no pair of catalog filenames can make a backup path equal the
    // lock path, and `check_path` reserves the exact `.art-term-lock`
    // name so no catalog can squat inside it.
    for (name, url) in [
        ("team.lock", "https://lock.test"),
        ("team.pre-desktops", "https://pre.test"),
    ] {
        let store = HostStore::load(dir.path().join(name), Arc::new(FixtureCipher)).unwrap();
        store
            .add("Host".into(), url.into(), secret(), None)
            .unwrap();
        store
            .save_desktop(
                None,
                None,
                "Screen".into(),
                "https://screen.test/mcp".into(),
                Some(secret()),
            )
            .unwrap();
    }
    // Flat backups hold each catalog's own pre-desktop bytes — the
    // second catalog's backup must NOT have been consumed by the
    // first catalog's (former) lock name.
    let backup_a = std::fs::read(dir.path().join("team.pre-desktops.lock")).unwrap();
    let backup_b = std::fs::read(dir.path().join("team.pre-desktops.pre-desktops")).unwrap();
    assert!(String::from_utf8(backup_a.clone())
        .unwrap()
        .contains("https://lock.test"));
    assert!(String::from_utf8(backup_b.clone())
        .unwrap()
        .contains("https://pre.test"));
    assert_ne!(backup_a, backup_b);
    // Both catalogs share the ONE `.art-term-lock/` directory holding
    // an empty `lock` file — a directory, never a file that could be
    // mistaken for a backup.
    let lock_dir = dir.path().join(".art-term-lock");
    assert!(std::fs::metadata(&lock_dir).unwrap().is_dir());
    let lock = std::fs::metadata(lock_dir.join("lock")).unwrap();
    assert!(lock.is_file() && lock.len() == 0);
    // `team.pre-desktops.lock` is the flat backup FILE for `team.lock`,
    // not a directory and not a lock artifact.
    assert!(std::fs::metadata(dir.path().join("team.pre-desktops.lock"))
        .unwrap()
        .is_file());
}

#[cfg(unix)]
#[test]
fn stray_file_at_lock_dir_path_fails_loudly() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.toml");
    let store = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    store
        .add("Host".into(), "https://host.test".into(), secret(), None)
        .unwrap();
    // Squat the shared lock directory name with a regular file. The
    // save must fail loudly with Storage rather than silently
    // replacing or ignoring it.
    let lock_dir = dir.path().join(".art-term-lock");
    std::fs::remove_dir_all(&lock_dir).unwrap();
    std::fs::write(&lock_dir, b"not a dir").unwrap();
    let before = std::fs::read(&path).unwrap();
    assert!(matches!(
        store.add(
            "Second".into(),
            "https://second.test".into(),
            secret(),
            None
        ),
        Err(ApiError::Storage)
    ));
    assert!(matches!(
        store.save_desktop(
            None,
            None,
            "Screen".into(),
            "https://screen.test/mcp".into(),
            Some(secret()),
        ),
        Err(ApiError::Storage)
    ));
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[cfg(unix)]
#[test]
fn long_catalog_names_use_bounded_derived_sidecars() {
    let dir = tempfile::tempdir().unwrap();
    // ~240-byte stem: stem + ".pre-desktops.toml" exceeds NAME_MAX
    // (255), so the flat backup must fall back to a bounded hashed
    // name while the catalog itself (244 bytes) still persists
    // normally. The writer lock needs no per-name derivation at all —
    // it is the shared `.art-term-lock/` regardless of catalog name
    // length.
    let name = format!("{}.toml", "a".repeat(240));
    let path = dir.path().join(&name);
    let store = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    store
        .add("Host".into(), "https://host.test".into(), secret(), None)
        .unwrap();
    store
        .save_desktop(
            None,
            None,
            "Screen".into(),
            "https://screen.test/mcp".into(),
            Some(secret()),
        )
        .unwrap();
    // Bounded backup name: flat `pre-desktops-<hash>.toml` file, and
    // the shared `.art-term-lock/` directory holding the empty lock.
    let mut backups = Vec::new();
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("pre-desktops-") {
            backups.push(name);
        }
    }
    assert_eq!(backups.len(), 1);
    assert!(backups[0].len() <= 255);
    let lock_dir = dir.path().join(".art-term-lock");
    assert!(std::fs::metadata(&lock_dir).unwrap().is_dir());
    assert_eq!(std::fs::metadata(lock_dir.join("lock")).unwrap().len(), 0);
    // The backup holds the real pre-desktop catalog bytes.
    let backup = std::fs::read(dir.path().join(&backups[0])).unwrap();
    assert!(String::from_utf8(backup)
        .unwrap()
        .contains("https://host.test"));
    // Host-only saves keep working too (lock dir derivation bounded).
    store
        .add(
            "Second".into(),
            "https://second.test".into(),
            secret(),
            None,
        )
        .unwrap();
}

#[test]
fn catalog_paths_inside_the_lock_namespace_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("connections.toml");
    let store = HostStore::load(path.clone(), Arc::new(FixtureCipher)).unwrap();
    store
        .add("Host".into(), "https://host.test".into(), secret(), None)
        .unwrap();
    // The shared `.art-term-lock/` directory now exists with `lock`
    // inside; a catalog pointed INTO the reserved namespace must be
    // refused — its saves would otherwise atomically replace the lock
    // inode. Only the EXACT name `.art-term-lock` is reserved;
    // case/ignorable-fold variants resolve into it on casefold
    // filesystems and are rejected on every platform.
    for bad in [
        dir.path().join(".art-term-lock").join("lock"),
        dir.path().join(".art-term-lock").join("backup"),
        dir.path().join(".ART-TERM-LOCK").join("lock"),
        dir.path().join(".art-term-loc\u{212A}"),
        // Default-ignorable fold: casefold removes ZWJ, so this spells
        // the reserved name on fold-aware filesystems too.
        dir.path().join(".art-term-loc\u{200D}k"),
    ] {
        assert!(
            matches!(
                HostStore::load(bad.clone(), Arc::new(FixtureCipher)),
                Err(ApiError::Protocol)
            ),
            "load accepted {bad:?}"
        );
    }
    // Names that merely END with the old per-catalog suffix are NOT
    // reserved anymore — the lock is a single fixed directory, so
    // `x.art-term-lock` is an ordinary catalog file sharing the same
    // `.art-term-lock/` lock.
    let ordinary = dir.path().join("x.art-term-lock");
    let other = HostStore::load(ordinary, Arc::new(FixtureCipher)).unwrap();
    other
        .add("Host".into(), "https://other.test".into(), secret(), None)
        .unwrap();
    // The real catalog still works.
    store
        .save_desktop(
            None,
            None,
            "Screen".into(),
            "https://screen.test/mcp".into(),
            Some(secret()),
        )
        .unwrap();
    // LAST: a catalog file literally AT the reserved name is refused —
    // it would squat on the lock directory itself. (Checked after all
    // saves because replacing the directory with a file breaks them.)
    let squatter = dir.path().join(".art-term-lock");
    std::fs::remove_dir_all(&squatter).unwrap();
    std::fs::write(&squatter, "connections = []\n").unwrap();
    assert!(matches!(
        HostStore::load(squatter, Arc::new(FixtureCipher)),
        Err(ApiError::Protocol)
    ));
}
