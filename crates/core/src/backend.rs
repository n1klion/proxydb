use async_trait::async_trait;

use crate::ProxyError;

/// Successful result of a backend operation.
#[derive(Debug, Default)]
pub struct Output {
    /// Result payload, already converted to JSON and masked.
    pub data: serde_json::Value,
    /// Optional human/agent-facing note (e.g. "more documents available").
    pub notice: Option<String>,
    /// Number of returned items, recorded in the audit log.
    pub count: Option<usize>,
}

/// Human-readable form of a request for the audit log.
#[derive(Debug, Clone)]
pub struct QueryDescription {
    /// Database the query runs against, if applicable.
    pub db: Option<String>,
    /// The query in the database's native syntax (e.g. a mongosh command).
    pub query: String,
}

/// One configured database connection (an alias in the config).
///
/// The backend receives the raw `op` JSON from the client and is fully
/// responsible for parsing and validating it: the daemon is the security
/// boundary, the client is untrusted.
#[async_trait]
pub trait Connection: Send + Sync {
    /// Backend name, e.g. `"mongo"`. Must match the CLI subcommand.
    fn kind(&self) -> &'static str;

    /// Cheap connectivity check used by `proxydbd check` and at startup.
    async fn health(&self) -> Result<(), ProxyError> {
        Ok(())
    }

    /// Render `op` in the database's native query syntax for the audit log.
    /// `None` if the operation is malformed (the raw request is logged instead).
    fn describe(&self, _op: &serde_json::Value) -> Option<QueryDescription> {
        None
    }

    /// Execute a read-only operation.
    async fn execute(&self, op: serde_json::Value) -> Result<Output, ProxyError>;

    /// Stream records for a dump. Batches go to `tx`; the returned [`Output`] carries
    /// metadata (e.g. indexes). Must stop with an error when `tx` is closed.
    async fn export(
        &self,
        _op: serde_json::Value,
        _tx: tokio::sync::mpsc::Sender<Vec<serde_json::Value>>,
    ) -> Result<Output, ProxyError> {
        Err(ProxyError::bad_request(format!(
            "{} does not support dumps",
            self.kind()
        )))
    }
}
