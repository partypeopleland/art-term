//! Deterministic native-path driver, enabled only for local fixture builds.
#[cfg(all(debug_assertions, feature = "openab-fixture"))]
#[tokio::main]
async fn main() {
    use art_term_core::{
        instance_mcp::DesktopProfile,
        openab::{
            api::AdminClient,
            broker::{self, BrokerCommand, BrokerTarget},
            profiles::{HostProfile, HostSnapshot},
            session::SessionHandle,
            ShellOwnership,
        },
        secret::Secret,
    };
    use std::{
        io::Read,
        sync::{Arc, Mutex},
    };
    struct Owned(Mutex<Vec<String>>);
    impl ShellOwnership for Owned {
        fn mark(&self, n: &str) -> Result<(), art_term_core::openab::session::SessionError> {
            self.0.lock().unwrap().push(n.into());
            Ok(())
        }
        fn unmark(&self, _: &str) {}
    }
    let result = async {
        let mut raw = zeroize::Zeroizing::new(String::new());
        std::io::stdin().read_to_string(&mut raw)?;
        let v: serde_json::Value = serde_json::from_str(&raw)?;
        let ca = Arc::new(std::fs::read(v["ca"].as_str().unwrap())?);
        let api = AdminClient::fixture_ca(&ca)?;
        let host = HostSnapshot {
            profile: HostProfile {
                id: "fixture-host".into(),
                revision: 1,
                name: "Fixture".into(),
                base_url: v["origin"].as_str().unwrap().into(),
                credential_present: true,
                metadata: None,
            },
            credential: Secret::new(v["credential"].as_str().unwrap().into())?,
        };
        let owned = Arc::new(Owned(Mutex::new(vec![])));
        let (_cancel, cancel) = tokio::sync::watch::channel(0);
        let payload = &v["payload"];
        let snapshot = if payload["op"] == "configure" {
            Some(art_term_core::instance_mcp::DesktopSnapshot {
                profile: DesktopProfile {
                    id: payload["id"].as_str().unwrap().into(),
                    revision: payload["revision"].as_u64().unwrap(),
                    name: payload["name"].as_str().unwrap().into(),
                    mcp_url: payload["url"].as_str().unwrap().into(),
                    token_present: true,
                },
                token: Secret::new(payload["token"].as_str().unwrap().into())?,
            })
        } else {
            None
        };
        let verify_targets = (payload["op"] == "verify")
            .then(|| {
                serde_json::from_value::<Vec<BrokerTarget>>(payload["expected_targets"].clone())
            })
            .transpose()?;
        let command = match payload["op"].as_str() {
            Some("configure") => BrokerCommand::Configure(snapshot.as_ref().unwrap()),
            Some("current") => BrokerCommand::Current,
            Some("verify") => BrokerCommand::Verify {
                expected_targets: verify_targets.as_deref().unwrap_or(&[]),
            },
            Some("clear") => BrokerCommand::Clear,
            _ => anyhow::bail!("unsupported broker op"),
        };
        let reply = broker::execute(
            &api,
            host,
            v["binding"].as_str().unwrap(),
            command,
            owned.clone(),
            cancel,
            move |b, t, s, g| {
                let ca = ca.clone();
                async move { SessionHandle::attach_token_fixture(b, t, s, g, &ca).await }
            },
        )
        .await?;
        let mut out = serde_json::json!({"result":reply,"owned":owned.0.lock().unwrap().clone()});
        if let Some(snapshot) = snapshot {
            let shot = art_term_core::instance_mcp::screenshot(snapshot).await?;
            out["image"] = serde_json::Value::String(shot.to_base64());
        }
        Ok::<_, anyhow::Error>(out)
    }
    .await;
    match result {
        Ok(v) => println!("{v}"),
        Err(_) => {
            eprintln!("native fixture operation failed");
            std::process::exit(1);
        }
    }
}
#[cfg(not(all(debug_assertions, feature = "openab-fixture")))]
fn main() {
    panic!("fixture-only debug driver");
}
