//! art-term shared core: domain types, secrets, transports, stores and the
//! GitHub updater. Embedders (TUI, GUI, mobile) supply platform cipher and
//! UI; this crate owns every contract in between.
//!
//! Dependency DAG — lower layers never depend on higher ones:
//!
//! - `secret` — platform `CredentialCipher` contract and the `Secret`
//!   newtype. Leaf.
//! - `model` — pure domain types and canonical validation rules; no IO,
//!   no async, no other core module. Leaf.
//! - `image` — bounded PNG/JPEG validation shared by every preview path.
//!   Leaf.
//! - `release` — standalone GitHub release/update client. Leaf.
//! - `instance_mcp` — native MCP transport for Screens/desktops; sits on
//!   `image` + `model` + `secret` only.
//! - `openab` — the operator stack: `HostStore` (connections.toml), the
//!   admin API client, WSS sessions, history, screenshot preview, and the
//!   import/export codec; `legacy_connections` stays a private migration
//!   parser. Sits on the leaf modules; never on `instance_mcp`.
//!
//! Disk and wire formats keep their own strict private DTOs — `model`
//! types never cross a storage or protocol boundary by `serde(flatten)`.
pub mod image;
pub mod instance_mcp;
pub(crate) mod legacy_connections;
pub mod model;
pub mod openab;
pub mod release;
pub mod secret;
