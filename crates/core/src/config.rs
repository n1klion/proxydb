//! Daemon configuration (`~/.config/proxydb/config.toml`).
//!
//! The config never contains credentials directly: each connection's `uri`
//! is a reference resolved at daemon start (see [`crate::secret`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

pub const SOCKET_ENV: &str = "PROXYDB_SOCKET";
pub const CONFIG_ENV: &str = "PROXYDB_CONFIG";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Unix socket path. Default: `~/.proxydb/proxydb.sock`.
    pub socket: Option<String>,
    /// Audit log path (JSON Lines). Default: `~/.proxydb/audit.jsonl`.
    pub audit_log: Option<String>,
    /// Set to `false` to disable the audit log.
    #[serde(default = "yes")]
    pub audit: bool,
    #[serde(default)]
    pub connections: BTreeMap<String, ConnectionConfig>,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Deserialize)]
pub struct ConnectionConfig {
    /// Backend name: `mongo` or `clickhouse`.
    pub kind: String,
    /// Secret reference for the connection string: `env:VAR`, `file:/path`,
    /// `keychain:service[#account]` or `cmd:shell command`.
    pub uri: String,
    /// Default connection for its backend when `--conn` is not given.
    #[serde(default)]
    pub default: bool,
    /// Backend-specific settings (allowlist, masking, ...).
    #[serde(flatten)]
    pub settings: toml::Table,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read config {}: {e}", path.display()))?;
        let config: Config = toml::from_str(&text).map_err(|e| format!("invalid config {}: {e}", path.display()))?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<(), String> {
        if self.connections.is_empty() {
            return Err("config has no [connections.<alias>] sections".into());
        }
        let mut defaults: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for (name, c) in &self.connections {
            if name.is_empty() || !name.chars().all(|ch| ch.is_ascii_alphanumeric() || "-_.".contains(ch)) {
                return Err(format!("invalid connection alias {name:?}: use [A-Za-z0-9._-]"));
            }
            if c.default {
                defaults.entry(&c.kind).or_default().push(name);
            }
        }
        for (kind, names) in defaults {
            if names.len() > 1 {
                return Err(format!("more than one default connection for kind {kind}: {names:?}"));
            }
        }
        Ok(())
    }

    /// Resolve which alias to use for `backend` when the client did not pass `--conn`.
    pub fn default_for(&self, backend: &str) -> Option<&str> {
        let of_kind: Vec<_> = self.connections.iter().filter(|(_, c)| c.kind == backend).collect();
        of_kind
            .iter()
            .find(|(_, c)| c.default)
            .or(if of_kind.len() == 1 { of_kind.first() } else { None })
            .map(|(n, _)| n.as_str())
    }

    pub fn socket_path(&self) -> PathBuf {
        self.socket
            .as_deref()
            .map(expand_tilde)
            .unwrap_or_else(default_socket_path)
    }

    pub fn audit_path(&self) -> Option<PathBuf> {
        self.audit.then(|| {
            self.audit_log
                .as_deref()
                .map(expand_tilde)
                .unwrap_or_else(|| state_dir().join("audit.jsonl"))
        })
    }
}

fn home() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}

/// `~/.proxydb` — runtime state (socket, audit log).
pub fn state_dir() -> PathBuf {
    home().join(".proxydb")
}

pub fn default_socket_path() -> PathBuf {
    state_dir().join("proxydb.sock")
}

/// Socket path for the client: `$PROXYDB_SOCKET` or the default.
pub fn client_socket_path() -> PathBuf {
    std::env::var_os(SOCKET_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(default_socket_path)
}

/// Config path for the daemon: `$PROXYDB_CONFIG` or `~/.config/proxydb/config.toml`.
pub fn default_config_path() -> PathBuf {
    std::env::var_os(CONFIG_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config/proxydb/config.toml"))
}

pub fn expand_tilde(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => home().join(rest),
        None if p == "~" => home(),
        None => PathBuf::from(p),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_defaults() {
        let c: Config = toml::from_str(
            r#"
            [connections.prod]
            kind = "mongo"
            uri = "env:X"
            allow = ["app.*"]

            [connections.stage]
            kind = "mongo"
            uri = "env:Y"
            default = true
            "#,
        )
        .unwrap();
        c.validate().unwrap();
        assert_eq!(c.default_for("mongo"), Some("stage"));
        assert!(c.connections["prod"].settings.contains_key("allow"));
        assert_eq!(c.default_for("redis"), None);
    }

    #[test]
    fn single_connection_is_implicit_default() {
        let c: Config = toml::from_str("[connections.a]\nkind='mongo'\nuri='env:X'").unwrap();
        assert_eq!(c.default_for("mongo"), Some("a"));
    }

    #[test]
    fn two_defaults_rejected() {
        let c: Config = toml::from_str(
            "[connections.a]\nkind='mongo'\nuri='env:X'\ndefault=true\n[connections.b]\nkind='mongo'\nuri='env:Y'\ndefault=true",
        )
        .unwrap();
        assert!(c.validate().is_err());
    }
}
