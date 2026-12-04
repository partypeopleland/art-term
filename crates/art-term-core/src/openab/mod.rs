//! Native operator credentials, transactional Host profiles and HTTPS admin API.
//! No frontend DTO contains a credential; embedding platforms supply the cipher.
#[cfg(all(feature = "openab-fixture", not(debug_assertions)))]
compile_error!("openab-fixture is forbidden in release builds");
pub mod api;
pub mod broker;
mod ephemeral;
pub mod history;
pub mod profiles;
pub use ephemeral::ShellOwnership;
pub mod screenshot;
pub mod session;
#[cfg(test)]
mod tests;
pub mod transfer;
/// Install-relative roots for every host-side helper the core asks the
/// Shell to exec. The `$HOME/.local/share/art-term` layout is the
/// openab-runtime install contract (`scripts/openab-runtime`), shared
/// verbatim by the TS client — it is a deployment constant, not
/// per-platform configuration, so it lives here once instead of being
/// repeated inside each command string.
pub(crate) const PTY_DIR: &str = "$HOME/.local/share/art-term/openab-pty";
pub(crate) const TOOLS_DIR: &str = "$HOME/.local/share/art-term/tools";
pub(crate) fn pty_path(file: &str) -> String {
    format!("{PTY_DIR}/{file}")
}
pub(crate) fn tools_path(file: &str) -> String {
    format!("{TOOLS_DIR}/{file}")
}
