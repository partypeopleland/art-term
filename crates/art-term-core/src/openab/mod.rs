//! Native operator credentials, transactional Host profiles and HTTPS admin API.
//! No frontend DTO contains a credential; embedding platforms supply the cipher.
#[cfg(all(feature = "openab-fixture", not(debug_assertions)))]
compile_error!("openab-fixture is forbidden in release builds");
pub mod api;
pub mod broker;
mod catalog_path;
mod ephemeral;
pub mod history;
pub mod profiles;
pub use ephemeral::{is_auxiliary_shell_name, ShellOwnership};
pub mod screenshot;
pub mod session;
#[cfg(test)]
mod tests;
pub mod transfer;
