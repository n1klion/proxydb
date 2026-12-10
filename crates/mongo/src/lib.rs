//! MongoDB backend for proxydb.
//!
//! - [`proto`] — wire types for operations (shared by CLI and daemon, no driver deps).
//! - `policy`, `validate`, `mask`, `schema`, `backend` — daemon side (feature `server`).

pub mod proto;
pub mod shell;

#[cfg(feature = "server")]
mod backend;
#[cfg(feature = "server")]
pub mod mask;
#[cfg(feature = "server")]
pub mod policy;
#[cfg(feature = "server")]
pub mod schema;
#[cfg(feature = "server")]
pub mod validate;

#[cfg(feature = "server")]
pub use backend::MongoConnection;

/// Backend name used in the config (`kind = "mongo"`) and on the CLI (`proxydb mongo ...`).
pub const KIND: &str = "mongo";
