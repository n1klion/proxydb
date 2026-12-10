//! Client <-> daemon protocol: one JSON object per line over a unix socket.
//! The client sends a single [`Request`] and reads a single [`Response`].

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::ProxyError;

/// Maximum size of a single request line (requests are small; responses are not limited).
pub const MAX_REQUEST_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// Liveness check.
    Ping,
    /// List configured connection aliases (never includes credentials).
    Connections,
    /// Run a backend operation.
    Query {
        /// Connection alias; `None` means the default connection for `backend`.
        conn: Option<String>,
        /// Backend name, e.g. `"mongo"`.
        backend: String,
        /// Backend-specific operation.
        op: serde_json::Value,
    },
    /// Stream all matching records of one collection/keyspace. The daemon answers with
    /// any number of [`Chunk`] lines followed by a final [`Response`].
    Export {
        conn: Option<String>,
        backend: String,
        op: serde_json::Value,
    },
}

/// One batch of streamed records (canonical Extended JSON for mongo).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Chunk {
    pub chunk: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionInfo {
    pub name: String,
    pub kind: String,
    pub default: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Response {
    Ok {
        ok: monostate::True,
        data: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        notice: Option<String>,
    },
    Err {
        ok: monostate::False,
        error: ProxyError,
    },
}

impl Response {
    pub fn ok(data: serde_json::Value, notice: Option<String>) -> Self {
        Response::Ok {
            ok: monostate::True,
            data,
            notice,
        }
    }
    pub fn err(error: ProxyError) -> Self {
        Response::Err {
            ok: monostate::False,
            error,
        }
    }
}

/// Tiny literal-bool helpers so the wire format is `{"ok": true, ...}` / `{"ok": false, ...}`.
pub mod monostate {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    macro_rules! lit_bool {
        ($name:ident, $val:literal) => {
            #[derive(Debug, Clone, Copy, Default)]
            pub struct $name;
            impl Serialize for $name {
                fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                    s.serialize_bool($val)
                }
            }
            impl<'de> Deserialize<'de> for $name {
                fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                    if bool::deserialize(d)? == $val {
                        Ok($name)
                    } else {
                        Err(serde::de::Error::custom(concat!("expected ", stringify!($val))))
                    }
                }
            }
        };
    }
    lit_bool!(True, true);
    lit_bool!(False, false);
}

/// Read one JSON line. Returns `Ok(None)` on clean EOF.
pub async fn read_message<R, T>(reader: &mut R, limit: usize) -> Result<Option<T>, ProxyError>
where
    R: AsyncBufRead + Unpin,
    T: serde::de::DeserializeOwned,
{
    let mut buf = Vec::new();
    let mut limited = (&mut *reader).take(limit as u64 + 1);
    let n = limited
        .read_until(b'\n', &mut buf)
        .await
        .map_err(|e| ProxyError::internal(format!("socket read failed: {e}")))?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > limit {
        return Err(ProxyError::bad_request(format!("message exceeds {limit} bytes")));
    }
    serde_json::from_slice(&buf)
        .map(Some)
        .map_err(|e| ProxyError::bad_request(format!("invalid message: {e}")))
}

/// Write one JSON line and flush.
pub async fn write_message<W, T>(writer: &mut W, msg: &T) -> Result<(), ProxyError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let mut bytes = serde_json::to_vec(msg).map_err(|e| ProxyError::internal(format!("serialize failed: {e}")))?;
    bytes.push(b'\n');
    writer
        .write_all(&bytes)
        .await
        .map_err(|e| ProxyError::internal(format!("socket write failed: {e}")))?;
    writer
        .flush()
        .await
        .map_err(|e| ProxyError::internal(format!("socket flush failed: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_wire_format() {
        let ok = serde_json::to_value(Response::ok(serde_json::json!([1]), None)).unwrap();
        assert_eq!(ok, serde_json::json!({"ok": true, "data": [1]}));
        let err = serde_json::to_value(Response::err(ProxyError::denied("nope"))).unwrap();
        assert_eq!(
            err,
            serde_json::json!({"ok": false, "error": {"kind": "denied", "message": "nope"}})
        );
        let back: Response = serde_json::from_value(err).unwrap();
        assert!(matches!(back, Response::Err { .. }));
    }
}
