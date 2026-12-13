//! App-owned short-lived Shell lifecycle shared by the legacy preview
//! transport, the native history helper and the tools broker control
//! channel. One `EphemeralShell` marks a reserved name, creates the Shell,
//! attaches with the minted token and guarantees a bounded DELETE plus
//! ownership release — on success, error, cancel, or drop.
use super::{
    api::{AdminClient, ApiError, SessionGrant},
    profiles::HostSnapshot,
    session::{SessionBinding, SessionError, SessionHandle},
};
use crate::secret::Secret;
use std::sync::Arc;
use tokio::sync::watch;

/// Reserved App-owned Shell name prefix (`mcshot-` + 24 lowercase hex ≤ 32).
/// Regression scripts across every platform identify App-owned shells by
/// this exact prefix; it must never change.
pub(crate) const SHELL_PREFIX: &str = "mcshot-";
pub fn is_auxiliary_shell_name(name: &str) -> bool {
    name.strip_prefix(SHELL_PREFIX).is_some_and(|suffix| {
        suffix.len() == 24
            && suffix
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}
/// Total cleanup time for DELETE and any transient retries.
const CLEANUP_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

/// `mcshot-` + 24 random hex — a valid `[a-z0-9-]{1,32}` name.
pub(crate) fn new_shell_name() -> String {
    let raw = uuid::Uuid::new_v4().simple().to_string();
    format!("{SHELL_PREFIX}{}", &raw[..24])
}
pub(crate) fn new_nonce() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}
/// Name format only. Ownership and visibility require an explicit registry entry.
#[cfg(test)]
pub(crate) fn is_preview_name(name: &str) -> bool {
    name.starts_with(SHELL_PREFIX)
}

/// App-side ownership registry. A marked name is hidden from the
/// selectable session list; `unmark` runs only after a confirmed DELETE.
/// A failed cleanup leaves the mark so the name stays owned and retryable
/// instead of being silently forgotten.
pub trait ShellOwnership: Send + Sync {
    fn mark(&self, name: &str) -> Result<(), SessionError>;
    fn unmark(&self, name: &str);
}

/// A marked, created and attached short-lived Shell. The handle stays
/// owned here until `close` (or drop); the DELETE is bounded and the
/// ownership mark is released only on `Ok` or `SessionMissing`.
pub(crate) struct EphemeralShell {
    api: AdminClient,
    host: Option<HostSnapshot>,
    name: String,
    ownership: Arc<dyn ShellOwnership>,
    handle: Option<SessionHandle>,
}
impl EphemeralShell {
    /// Mark → create → conflict-disarm → grant/session check → attach, all
    /// bounded by the single absolute `deadline` supplied by the caller.
    /// `attach` is called as `attach(binding, token, 0, 1)`; fixture-aware
    /// transports are supplied by the embedding platform. `cancel`, when
    /// supplied, aborts the attempt the same way. A failed, cancelled or
    /// timed-out attempt still awaits one bounded DELETE — with its own
    /// cleanup deadline — before returning, so the future never resolves
    /// while cleanup is still in flight and callers may safely join their
    /// worker afterwards. Dropping the future mid-attempt still falls back
    /// to the bounded background DELETE in `Drop`.
    pub(crate) async fn open<F, Fut>(
        api: &AdminClient,
        host: HostSnapshot,
        ownership: Arc<dyn ShellOwnership>,
        attach: F,
        deadline: tokio::time::Instant,
        cancel: Option<&mut watch::Receiver<u64>>,
    ) -> Result<Self, SessionError>
    where
        F: FnOnce(SessionBinding, Secret, u64, u64) -> Fut,
        Fut: std::future::Future<Output = Result<SessionHandle, SessionError>>,
    {
        let name = new_shell_name();
        ownership.mark(&name)?;
        let mut shell = Self {
            api: api.clone(),
            host: Some(host),
            name,
            ownership,
            handle: None,
        };
        let result = {
            let attempt = shell.attach(attach);
            tokio::pin!(attempt);
            tokio::select! {
                biased;
                _ = wait_cancel(cancel) => Err(SessionError::Cancelled),
                result = tokio::time::timeout_at(deadline, &mut attempt) => {
                    result.unwrap_or(Err(SessionError::Timeout))
                }
            }
        };
        match result {
            Ok(()) => Ok(shell),
            Err(error) => {
                // The DELETE keeps its own bounded deadline even when the
                // operation deadline already expired or was cancelled.
                shell.delete().await;
                Err(error)
            }
        }
    }
    async fn attach<F, Fut>(&mut self, attach: F) -> Result<(), SessionError>
    where
        F: FnOnce(SessionBinding, Secret, u64, u64) -> Fut,
        Fut: std::future::Future<Output = Result<SessionHandle, SessionError>>,
    {
        let host = self.host.as_ref().ok_or(SessionError::Internal)?;
        let grant: SessionGrant = match self.api.create(host, &self.name).await {
            Ok(grant) => grant,
            Err(super::api::ApiError::StateChanged) => {
                // Explicit conflict proves this call did not create the
                // existing Shell: release the mark without deleting.
                self.disarm();
                return Err(SessionError::StateChanged);
            }
            Err(error) => return Err(SessionError::from(error)),
        };
        if grant.session != self.name {
            return Err(SessionError::Protocol);
        }
        let binding = SessionBinding::from_grant(host.profile.clone(), &grant)?;
        let handle = attach(binding, grant.token, 0, 1).await?;
        self.handle = Some(handle);
        Ok(())
    }
    pub(crate) fn name(&self) -> &str {
        &self.name
    }
    /// The attached handle, `None` only after `take_handle`.
    pub(crate) fn handle(&self) -> Option<&SessionHandle> {
        self.handle.as_ref()
    }
    /// Take the handle out for owners that manage shutdown themselves
    /// (the history channel hard-closes before deleting the Shell).
    pub(crate) fn take_handle(&mut self) -> Option<SessionHandle> {
        self.handle.take()
    }
    /// Shutdown the handle, then run bounded cleanup; the ownership mark is
    /// released only when the DELETE succeeds or the Shell is already gone.
    pub(crate) async fn close(mut self) {
        if let Some(handle) = self.handle.take() {
            handle.shutdown().await;
        }
        self.delete().await;
    }
    /// Bounded DELETE with transient retries; releases the mark on success or on a
    /// proven-missing Shell. Safe to call repeatedly.
    pub(crate) async fn delete(&mut self) {
        let Some(host) = self.host.as_ref() else {
            return;
        };
        if delete_owned(&self.api, host, &self.name).await {
            self.disarm();
        }
    }
    /// Release the ownership mark and disarm the RAII cleanup without a
    /// DELETE — only for a proven create conflict.
    fn disarm(&mut self) {
        self.ownership.unmark(&self.name);
        self.host = None;
    }
}
async fn delete_owned(api: &AdminClient, host: &HostSnapshot, name: &str) -> bool {
    tokio::time::timeout(CLEANUP_DEADLINE, async {
        for delay in [0, 100, 250] {
            if delay != 0 {
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            }
            match api.delete(host, name).await {
                Ok(()) | Err(ApiError::SessionMissing) => return true,
                Err(ApiError::Transport | ApiError::Timeout | ApiError::GatewayUnavailable) => (),
                Err(_) => return false,
            }
        }
        false
    })
    .await
    .unwrap_or(false)
}

/// Pends until the caller's cancel channel reports a change; without a
/// channel it never resolves, leaving the deadline arm as the only exit.
async fn wait_cancel(cancel: Option<&mut watch::Receiver<u64>>) {
    match cancel {
        Some(receiver) => {
            let _ = receiver.changed().await;
        }
        None => std::future::pending::<()>().await,
    }
}
impl Drop for EphemeralShell {
    fn drop(&mut self) {
        let Some(host) = self.host.take() else {
            return;
        };
        let api = self.api.clone();
        let name = self.name.clone();
        let ownership = self.ownership.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if delete_owned(&api, &host, &name).await {
                    ownership.unmark(&name);
                }
            });
        }
    }
}
