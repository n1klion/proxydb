//! Shared building blocks for proxydb: the client <-> daemon protocol, daemon
//! configuration, secret resolution, audit logging and the [`Connection`]
//! trait every database backend implements.

pub mod audit;
pub mod backend;
pub mod client;
pub mod config;
pub mod error;
pub mod glob;
pub mod protocol;
pub mod secret;

pub use backend::{Connection, Output, QueryDescription};
pub use error::{ErrorKind, ProxyError};
