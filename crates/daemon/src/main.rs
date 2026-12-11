//! proxydbd — the trusted half of proxydb.
//!
//! Runs under the human user's control, resolves credentials from the config,
//! listens on a unix socket and executes only validated read-only requests.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand};
use proxydb_core::audit::{AuditLog, AuditRecord, now};
use proxydb_core::config::{Config, default_config_path};
use proxydb_core::protocol::{
    Chunk, ConnectionInfo, MAX_REQUEST_BYTES, Request, Response, read_message, write_message,
};
use proxydb_core::{Connection, ProxyError, secret};
use tokio::io::BufReader;
use tokio::net::{UnixListener, UnixStream};

#[derive(Parser)]
#[command(
    name = "proxydbd",
    version,
    about = "proxydb daemon: holds DB credentials and serves read-only requests over a unix socket",
    long_about = "proxydb daemon: holds DB credentials and serves read-only requests from the `proxydb` CLI over a unix socket.\n\nRun it yourself (not from the agent). Credentials are referenced from the config via env:, file:, keychain: or cmd: and never leave this process."
)]
struct Cli {
    /// Config file [default: $PROXYDB_CONFIG or ~/.config/proxydb/config.toml]
    #[arg(long, short, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the daemon in the foreground
    Run,
    /// Validate the config, resolve credentials and ping every connection, then exit
    Check,
}

struct Conn {
    kind: String,
    default: bool,
    inner: Arc<dyn Connection>,
}

struct State {
    config: Config,
    conns: BTreeMap<String, Conn>,
    audit: Option<AuditLog>,
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let path = cli.config.unwrap_or_else(default_config_path);
    let code = match run(cli.command, &path).await {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("proxydbd: {e}");
            1
        }
    };
    std::process::exit(code);
}

async fn run(cmd: Cmd, config_path: &Path) -> Result<(), String> {
    let config = Config::load(config_path)?;
    let conns = connect_all(&config).await?;
    match cmd {
        Cmd::Check => {
            let mut failed = false;
            for (name, c) in &conns {
                match ping(c).await {
                    Ok(()) => println!("{name} ({}): ok", c.kind),
                    Err(e) => {
                        failed = true;
                        println!("{name} ({}): FAILED: {e}", c.kind);
                    }
                }
            }
            if failed {
                Err("some connections failed".into())
            } else {
                Ok(())
            }
        }
        Cmd::Run => {
            for (name, c) in &conns {
                match ping(c).await {
                    Ok(()) => eprintln!("proxydbd: {name} ({}): connected", c.kind),
                    Err(e) => eprintln!("proxydbd: warning: {name} ({}): ping failed: {e}", c.kind),
                }
            }
            let audit = match config.audit_path() {
                Some(p) => Some(
                    AuditLog::open(&p)
                        .await
                        .map_err(|e| format!("cannot open audit log {}: {e}", p.display()))?,
                ),
                None => None,
            };
            let socket = config.socket_path();
            let state = Arc::new(State { config, conns, audit });
            serve(state, &socket).await
        }
    }
}

async fn connect_all(config: &Config) -> Result<BTreeMap<String, Conn>, String> {
    let mut out = BTreeMap::new();
    for (name, c) in &config.connections {
        let uri = secret::resolve(&c.uri).map_err(|e| format!("connection {name}: {e}"))?;
        let inner: Arc<dyn Connection> = match c.kind.as_str() {
            proxydb_mongo::KIND => Arc::new(
                proxydb_mongo::MongoConnection::connect(&uri, c.settings.clone())
                    .await
                    .map_err(|e| format!("connection {name}: {e}"))?,
            ),
            proxydb_clickhouse::KIND => Arc::new(
                proxydb_clickhouse::ClickHouseConnection::connect(&uri, c.settings.clone())
                    .await
                    .map_err(|e| format!("connection {name}: {e}"))?,
            ),
            other => {
                return Err(format!(
                    "connection {name}: unsupported kind {other:?} (supported: mongo, clickhouse)"
                ));
            }
        };
        out.insert(
            name.clone(),
            Conn {
                kind: c.kind.clone(),
                default: c.default,
                inner,
            },
        );
    }
    Ok(out)
}

async fn ping(c: &Conn) -> Result<(), String> {
    match tokio::time::timeout(Duration::from_secs(10), c.inner.health()).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => Err(e.message),
        Err(_) => Err("timed out after 10s".into()),
    }
}

async fn serve(state: Arc<State>, socket: &Path) -> Result<(), String> {
    if let Some(dir) = socket.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("cannot chmod {}: {e}", dir.display()))?;
    }
    if socket.exists() {
        if UnixStream::connect(socket).await.is_ok() {
            return Err(format!("another proxydbd is already listening on {}", socket.display()));
        }
        std::fs::remove_file(socket).map_err(|e| format!("cannot remove stale socket: {e}"))?;
    }
    let listener = UnixListener::bind(socket).map_err(|e| format!("cannot bind {}: {e}", socket.display()))?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("cannot chmod socket: {e}"))?;

    eprintln!("proxydbd: listening on {}", socket.display());
    if let Some(a) = &state.audit {
        eprintln!("proxydbd: audit log {}", a.path().display());
    }

    let shutdown = async {
        let mut term =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    };
    tokio::pin!(shutdown);

    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    let state = state.clone();
                    tokio::spawn(async move { handle(state, stream).await });
                }
                Err(e) => eprintln!("proxydbd: accept failed: {e}"),
            },
        }
    }
    let _ = std::fs::remove_file(socket);
    eprintln!("proxydbd: stopped");
    Ok(())
}

async fn handle(state: Arc<State>, stream: UnixStream) {
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    loop {
        let response = match read_message::<_, Request>(&mut reader, MAX_REQUEST_BYTES).await {
            Ok(None) => return,
            Ok(Some(Request::Export { conn, backend, op })) => export(&state, &mut write, conn, backend, op).await,
            Ok(Some(req)) => dispatch(&state, req).await,
            Err(e) => Response::err(e),
        };
        if write_message(&mut write, &response).await.is_err() {
            return;
        }
    }
}

async fn dispatch(state: &State, req: Request) -> Response {
    match req {
        Request::Ping => Response::ok(
            serde_json::json!({ "status": "ok", "version": env!("CARGO_PKG_VERSION") }),
            None,
        ),
        Request::Connections => {
            let list: Vec<ConnectionInfo> = state
                .conns
                .iter()
                .map(|(name, c)| ConnectionInfo {
                    name: name.clone(),
                    kind: c.kind.clone(),
                    default: c.default || state.config.default_for(&c.kind) == Some(name),
                })
                .collect();
            Response::ok(serde_json::to_value(list).unwrap_or_default(), None)
        }
        Request::Query { conn, backend, op } => {
            let started = Instant::now();
            let alias = conn
                .clone()
                .or_else(|| state.config.default_for(&backend).map(str::to_string));
            let result = query(state, alias.as_deref(), &backend, op.clone()).await;
            audit(state, alias.as_deref(), &backend, &op, false, &result, started).await;
            match result {
                Ok(o) => Response::ok(o.data, o.notice),
                Err(e) => Response::err(e),
            }
        }
        Request::Export { .. } => Response::err(ProxyError::internal("export must be handled as a stream")),
    }
}

/// Stream a dump: chunks are forwarded to the client as they arrive, then the final response.
async fn export(
    state: &State,
    write: &mut tokio::net::unix::OwnedWriteHalf,
    conn: Option<String>,
    backend: String,
    op: serde_json::Value,
) -> Response {
    let started = Instant::now();
    let alias = conn.or_else(|| state.config.default_for(&backend).map(str::to_string));
    let result = match resolve(state, alias.as_deref(), &backend) {
        Err(e) => Err(e),
        Ok(c) => {
            let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<serde_json::Value>>(4);
            let producer = c.inner.export(op.clone(), tx);
            let forward = async {
                while let Some(chunk) = rx.recv().await {
                    if write_message(write, &Chunk { chunk }).await.is_err() {
                        break; // client went away; dropping rx stops the producer
                    }
                }
            };
            let (result, ()) = tokio::join!(producer, forward);
            result
        }
    };
    audit(state, alias.as_deref(), &backend, &op, true, &result, started).await;
    match result {
        Ok(o) => Response::ok(o.data, o.notice),
        Err(e) => Response::err(e),
    }
}

async fn audit(
    state: &State,
    alias: Option<&str>,
    backend: &str,
    op: &serde_json::Value,
    export: bool,
    result: &Result<proxydb_core::Output, ProxyError>,
    started: Instant,
) {
    let Some(log) = &state.audit else { return };
    let described = alias
        .and_then(|a| state.conns.get(a))
        .filter(|c| c.kind == backend)
        .and_then(|c| c.inner.describe(op));
    let (status, error, count) = match result {
        Ok(o) => ("ok", None, o.count),
        Err(e) => (
            if e.kind == proxydb_core::ErrorKind::Denied {
                "denied"
            } else {
                "error"
            },
            Some(e.message.as_str()),
            None,
        ),
    };
    log.write(&AuditRecord {
        ts: now(),
        conn: alias,
        backend: Some(backend),
        db: described.as_ref().and_then(|d| d.db.as_deref()),
        query: described.as_ref().map(|d| d.query.as_str()),
        op: if described.is_none() { Some(op) } else { None },
        export,
        status,
        error,
        count,
        duration_ms: started.elapsed().as_millis(),
    })
    .await;
}

async fn query(
    state: &State,
    alias: Option<&str>,
    backend: &str,
    op: serde_json::Value,
) -> Result<proxydb_core::Output, ProxyError> {
    resolve(state, alias, backend)?.inner.execute(op).await
}

fn resolve<'a>(state: &'a State, alias: Option<&str>, backend: &str) -> Result<&'a Conn, ProxyError> {
    let names = || {
        state
            .conns
            .iter()
            .filter(|(_, c)| c.kind == backend)
            .map(|(n, _)| n.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let alias = alias.ok_or_else(|| {
        ProxyError::bad_request(format!(
            "no default {backend} connection; pass --conn <alias> (available: {})",
            names()
        ))
    })?;
    let conn = state.conns.get(alias).ok_or_else(|| {
        ProxyError::bad_request(format!(
            "unknown connection {alias:?} (available {backend} connections: {})",
            names()
        ))
    })?;
    if conn.kind != backend {
        return Err(ProxyError::bad_request(format!(
            "connection {alias:?} is a {} connection, not {backend}",
            conn.kind
        )));
    }
    Ok(conn)
}
