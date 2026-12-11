//! ClickHouse backend for proxydb.
//!
//! - [`proto`] — wire types for operations (shared by CLI and daemon, no HTTP deps).
//! - [`lexer`] — port of ClickHouse's SQL lexer; [`validate`] — read-only checks.
//! - `backend` — daemon side (feature `server`): HTTP interface with `readonly=1`.

pub mod lexer;
pub mod proto;
pub mod validate;

#[cfg(feature = "server")]
mod backend;

#[cfg(feature = "server")]
pub use backend::ClickHouseConnection;

/// Backend name used in the config (`kind = "clickhouse"`) and in the protocol.
pub const KIND: &str = "clickhouse";
