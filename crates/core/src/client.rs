//! Client side of the protocol, used by the `proxydb` CLI.

use std::path::Path;

use tokio::io::BufReader;
use tokio::net::UnixStream;

use crate::ProxyError;
use crate::protocol::{Chunk, Request, Response, read_message, write_message};

/// Maximum size of one streamed line.
const MAX_FRAME_BYTES: usize = 512 * 1024 * 1024;

/// Send a streaming request; `on_chunk` is called for every batch before the final response.
pub async fn call_stream(
    socket: &Path,
    request: &Request,
    mut on_chunk: impl FnMut(Vec<serde_json::Value>) -> Result<(), ProxyError>,
) -> Result<Response, ProxyError> {
    let stream = connect(socket).await?;
    let (read, mut write) = stream.into_split();
    write_message(&mut write, request).await?;
    let mut reader = BufReader::new(read);
    loop {
        let frame: serde_json::Value = read_message(&mut reader, MAX_FRAME_BYTES)
            .await?
            .ok_or_else(|| ProxyError::internal("daemon closed the connection mid-stream"))?;
        if frame.get("chunk").is_some() {
            let chunk: Chunk =
                serde_json::from_value(frame).map_err(|e| ProxyError::internal(format!("bad chunk frame: {e}")))?;
            on_chunk(chunk.chunk)?;
        } else {
            return serde_json::from_value(frame).map_err(|e| ProxyError::internal(format!("bad response frame: {e}")));
        }
    }
}

async fn connect(socket: &Path) -> Result<UnixStream, ProxyError> {
    UnixStream::connect(socket).await.map_err(|e| {
        ProxyError::internal(format!(
            "cannot connect to proxydbd at {}: {e}. Is the daemon running? (ask the user to start `proxydbd run`)",
            socket.display()
        ))
    })
}

/// Send one request to the daemon and wait for its response.
pub async fn call(socket: &Path, request: &Request) -> Result<Response, ProxyError> {
    let stream = connect(socket).await?;
    let (read, mut write) = stream.into_split();
    write_message(&mut write, request).await?;
    let mut reader = BufReader::new(read);
    read_message(&mut reader, MAX_FRAME_BYTES)
        .await?
        .ok_or_else(|| ProxyError::internal("daemon closed the connection without a response"))
}
