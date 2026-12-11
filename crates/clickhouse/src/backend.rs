//! Execution of validated read-only SQL against ClickHouse over its HTTP interface.

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use proxydb_core::{Connection, Output, ProxyError, QueryDescription};
use reqwest::Url;
use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;
use tokio::sync::OnceCell;

use crate::proto::{
    ChOp, DATABASES_SQL, DESCRIBE_COLUMNS_SQL, DESCRIBE_TABLE_SQL, ExplainArgs, QueryArgs, TABLES_SQL, render,
};
use crate::validate::{SqlError, check_ast, check_sql, has_settings_node};

/// Stop reading a result after this many bytes (protects the daemon and the client).
const MAX_RESULT_BYTES: usize = 256 * 1024 * 1024;
/// Error bodies are short; never buffer more than this for a message.
const MAX_ERROR_BYTES: usize = 64 * 1024;
/// Time limit for the `EXPLAIN AST` validation round-trip.
const AST_TIMEOUT_SECS: u64 = 30;
/// Extra client-side slack over `max_execution_time` before the HTTP request is aborted.
const HTTP_SLACK_SECS: u64 = 10;

fn default_timeout() -> u64 {
    60
}

/// Per-connection settings in the config (`[connections.<alias>]`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ChSettings {
    /// Default `max_execution_time` in seconds.
    #[serde(default = "default_timeout")]
    timeout: u64,
    /// Upper bound for a per-query `--timeout` (defaults to `timeout`).
    max_timeout: Option<u64>,
}

pub struct ClickHouseConnection {
    http: reqwest::Client,
    base: Url,
    user: String,
    password: String,
    database: Option<String>,
    timeout: u64,
    max_timeout: u64,
    /// `system.table_functions`, loaded on first use.
    table_functions: OnceCell<HashSet<String>>,
    /// How settings reach the server, detected on first use.
    mode: OnceCell<Mode>,
    /// Strings that must never appear in error messages (URI, password).
    secrets: Vec<String>,
}

/// Read-only probe: the profile's `readonly`, the effective `max_execution_time` and database.
const PROBE_SQL: &str =
    "SELECT toUInt64(getSetting('readonly')), toUInt64(getSetting('max_execution_time')), currentDatabase()";

/// How the daemon's settings (`max_execution_time`, `limit`, `readonly=1`) reach the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Via {
    /// URL parameters (plain ClickHouse HTTP interface).
    Url,
    /// A `SETTINGS` clause appended to the query (a proxy in front drops URL settings).
    Clause,
    /// Neither takes effect: only proxydb's validation protects the data.
    Off,
}

/// Detected per connection:
/// - `level` — `readonly` of the user's own profile: 0 → the daemon adds `readonly=1`;
///   2 → already read-only (`readonly` itself cannot be changed); 1 → no setting may be changed at all;
/// - `via` — how settings are delivered;
/// - `database_param` — whether the `database` URL parameter reaches the server.
#[derive(Debug, Clone, Copy)]
struct Mode {
    level: u8,
    via: Via,
    database_param: bool,
}

impl Mode {
    /// No settings at all: used for the detection probes.
    const BARE: Mode = Mode {
        level: 1,
        via: Via::Off,
        database_param: true,
    };
}

/// A result set: column names/types and rows (JSON values).
struct Rows {
    columns: Vec<(String, String)>,
    rows: Vec<Vec<Value>>,
    more: bool,
}

impl Rows {
    fn objects(self) -> Vec<Value> {
        self.rows
            .into_iter()
            .map(|r| {
                Value::Object(
                    self.columns
                        .iter()
                        .map(|(n, _)| n.clone())
                        .zip(r)
                        .collect::<serde_json::Map<_, _>>(),
                )
            })
            .collect()
    }

    fn table(self) -> Value {
        let columns: Vec<Value> = self
            .columns
            .into_iter()
            .map(|(name, ty)| serde_json::json!({ "name": name, "type": ty }))
            .collect();
        serde_json::json!({ "columns": columns, "rows": self.rows })
    }
}

fn decode(s: &str) -> String {
    percent_encoding::percent_decode_str(s).decode_utf8_lossy().into_owned()
}

impl ClickHouseConnection {
    pub async fn connect(uri: &str, settings: toml::Table) -> Result<Self, String> {
        for (key, issue) in [("allow", 4), ("mask", 5)] {
            if settings.contains_key(key) {
                return Err(format!(
                    "`{key}` is not supported for clickhouse connections yet \
                     (https://github.com/n1klion/proxydb/issues/{issue}); use ClickHouse grants for the proxydb user"
                ));
            }
        }
        let settings: ChSettings = toml::Value::Table(settings)
            .try_into()
            .map_err(|e| format!("invalid clickhouse settings: {e}"))?;
        if settings.timeout == 0 {
            return Err("timeout must be > 0 seconds".into());
        }
        let max_timeout = settings.max_timeout.unwrap_or(settings.timeout);
        if max_timeout < settings.timeout {
            return Err(format!(
                "max_timeout ({max_timeout}s) must be >= timeout ({}s)",
                settings.timeout
            ));
        }

        let mut secrets = vec![uri.to_string()];
        let mut url = Url::parse(uri).map_err(|e| format!("invalid clickhouse URI: {e}"))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(format!(
                "clickhouse URI must be http:// or https:// (HTTP interface, ports 8123/8443), got {}://",
                url.scheme()
            ));
        }
        let user = match decode(url.username()) {
            u if u.is_empty() => "default".to_string(),
            u => u,
        };
        let password = url.password().map(decode).unwrap_or_default();
        if !password.is_empty() {
            secrets.push(password.clone());
            if let Some(raw) = url.password() {
                secrets.push(raw.to_string());
            }
        }
        let mut database = None;
        for (k, v) in url.query_pairs() {
            match k.as_ref() {
                "database" => database = Some(v.into_owned()),
                other => {
                    return Err(format!(
                        "unsupported clickhouse URI parameter {other:?}: only `database` is allowed"
                    ));
                }
            }
        }
        url.set_query(None);
        url.set_fragment(None);
        let _ = url.set_username("");
        let _ = url.set_password(None);
        if !url.path().ends_with('/') {
            let p = format!("{}/", url.path());
            url.set_path(&p);
        }

        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| redact(&format!("cannot create HTTP client: {e}"), &secrets))?;
        Ok(Self {
            http,
            base: url,
            user,
            password,
            database,
            timeout: settings.timeout,
            max_timeout,
            table_functions: OnceCell::new(),
            mode: OnceCell::new(),
            secrets,
        })
    }

    fn err(&self, msg: impl AsRef<str>) -> ProxyError {
        let msg = redact(msg.as_ref().trim(), &self.secrets);
        // Server-side read-only guard tripped: report as a policy denial.
        if msg.contains("(READONLY)") || msg.contains("(INTO_OUTFILE_NOT_ALLOWED)") || msg.contains("(ACCESS_DENIED)") {
            ProxyError::denied(msg)
        } else {
            ProxyError::backend(msg)
        }
    }

    fn effective_timeout(&self, requested: Option<u64>) -> Result<u64, ProxyError> {
        match requested {
            None => Ok(self.timeout),
            Some(0) => Err(ProxyError::bad_request("--timeout must be > 0")),
            Some(t) if t > self.max_timeout => Err(ProxyError::bad_request(format!(
                "--timeout {t}s exceeds this connection's max_timeout ({}s)",
                self.max_timeout
            ))),
            Some(t) => Ok(t),
        }
    }

    /// How this connection applies its settings, detected once with read-only probes
    /// (`getSetting` changes nothing). See [`Mode`].
    async fn mode(&self) -> Result<Mode, ProxyError> {
        self.mode.get_or_try_init(|| self.detect_mode()).await.copied()
    }

    async fn detect_mode(&self) -> Result<Mode, ProxyError> {
        let none = BTreeMap::new();
        let read = |r: Rows| -> (u64, u64, String) {
            let row = r.rows.into_iter().next().unwrap_or_default();
            (
                row.first().and_then(Value::as_u64).unwrap_or(0),
                row.get(1).and_then(Value::as_u64).unwrap_or(0),
                row.get(2).and_then(Value::as_str).unwrap_or("").to_string(),
            )
        };
        // 1. The profile's own `readonly`, and whether the `database` URL parameter reaches the server.
        let (level, database_param) = match self
            .fetch_at(Mode::BARE, PROBE_SQL, Some("system"), &none, None, AST_TIMEOUT_SECS)
            .await
        {
            Ok(r) => {
                let (ro, _, db) = read(r);
                (ro as u8, db == "system")
            }
            Err(_) => {
                let bare = Mode {
                    database_param: false,
                    ..Mode::BARE
                };
                let (ro, _, _) = read(
                    self.fetch_at(bare, PROBE_SQL, None, &none, None, AST_TIMEOUT_SECS)
                        .await?,
                );
                (ro as u8, false)
            }
        };
        // 2. Which way of sending settings actually takes effect: URL parameters, or a SETTINGS
        //    clause in the query (proxies like chproxy drop unknown URL parameters).
        let mut via = Via::Off;
        if level != 1 {
            for candidate in [Via::Url, Via::Clause] {
                let m = Mode {
                    level,
                    via: candidate,
                    database_param,
                };
                if let Ok(r) = self.fetch_at(m, PROBE_SQL, None, &none, None, self.timeout).await {
                    let (ro, met, _) = read(r);
                    if met == self.timeout && (level != 0 || ro == 1) {
                        via = candidate;
                        break;
                    }
                }
            }
        }
        let who = format!(
            "ClickHouse user {:?} at {}",
            self.user,
            self.base.host_str().unwrap_or("?")
        );
        match (level, via) {
            (1, _) => eprintln!(
                "proxydbd: warning: {who} has readonly=1 in its profile, so proxydb cannot set max_execution_time; \
                 set it in the user's profile (proxydb still aborts the HTTP request after the timeout)"
            ),
            (_, Via::Clause) => eprintln!(
                "proxydbd: note: {who}: settings in the URL are dropped on the way to the server (a proxy such as \
                 chproxy?); sending them in the query's SETTINGS clause instead"
            ),
            (0, Via::Off) => eprintln!(
                "proxydbd: warning: {who}: the server ignores proxydb's settings (URL and SETTINGS clause), so \
                 readonly=1 and max_execution_time are NOT enforced by ClickHouse on this connection. Writes are \
                 still blocked by proxydb's SQL validation (lexer + EXPLAIN AST); the time limit is enforced by \
                 aborting the HTTP request. Use a ClickHouse user with readonly=1 in its profile for defense in depth"
            ),
            (_, Via::Off) => eprintln!(
                "proxydbd: warning: {who}: the server ignores max_execution_time from proxydb; the time limit is \
                 enforced by aborting the HTTP request"
            ),
            _ => {}
        }
        if !database_param && self.database.is_some() {
            eprintln!(
                "proxydbd: warning: {who}: the `database` parameter does not reach the server, so ?database= in the \
                 URI is ignored; qualify table names as db.table"
            );
        }
        Ok(Mode {
            level,
            via,
            database_param,
        })
    }

    /// Run one statement with settings applied as detected (see [`Mode`]).
    async fn fetch(
        &self,
        sql: &str,
        db: Option<&str>,
        params: &BTreeMap<String, String>,
        limit: Option<u64>,
        timeout: u64,
    ) -> Result<Rows, ProxyError> {
        let mode = self.mode().await?;
        self.fetch_at(mode, sql, db, params, limit, timeout).await
    }

    /// Settings go last (`readonly=1` at the very end), so nothing in the request can lift them;
    /// the query itself cannot carry SETTINGS (denied by the validator).
    async fn fetch_at(
        &self,
        mode: Mode,
        sql: &str,
        db: Option<&str>,
        params: &BTreeMap<String, String>,
        limit: Option<u64>,
        timeout: u64,
    ) -> Result<Rows, ProxyError> {
        let mut settings: Vec<(&str, String)> = Vec::new();
        if mode.level != 1 && mode.via != Via::Off {
            settings.push(("max_execution_time", timeout.to_string()));
            settings.push(("cancel_http_readonly_queries_on_client_close", "1".into()));
            if let Some(n) = limit {
                settings.push(("limit", n.saturating_add(1).to_string()));
            }
            if mode.level == 0 {
                settings.push(("readonly", "1".into()));
            }
        }
        if db.is_some() && !mode.database_param {
            return Err(ProxyError::bad_request(
                "this connection cannot set a default database (the `database` parameter does not reach the \
                 server, e.g. behind chproxy); qualify table names as db.table instead of -d/--db",
            ));
        }

        let mut url = self.base.clone();
        {
            let mut q = url.query_pairs_mut();
            if let Some(db) = db.or(self.database.as_deref().filter(|_| mode.database_param)) {
                q.append_pair("database", db);
            }
            q.append_pair("default_format", "JSONCompactEachRowWithNamesAndTypes");
            for (k, v) in params {
                if k.is_empty() || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    return Err(ProxyError::bad_request(format!(
                        "invalid parameter name {k:?}: use [A-Za-z0-9_]"
                    )));
                }
                q.append_pair(&format!("param_{k}"), v);
            }
            if mode.via == Via::Url {
                for (k, v) in &settings {
                    q.append_pair(k, v);
                }
            }
        }
        let body = if mode.via == Via::Clause && !settings.is_empty() {
            let list: Vec<String> = settings.iter().map(|(k, v)| format!("{k}={v}")).collect();
            // New line: the statement may end with a `--` comment.
            format!("{sql}\nSETTINGS {}", list.join(", "))
        } else {
            sql.to_string()
        };
        let server_limit = mode.level != 1 && mode.via != Via::Off;

        let resp = self
            .http
            .post(url)
            .header("X-ClickHouse-User", &self.user)
            .header("X-ClickHouse-Key", &self.password)
            // With max_execution_time applied the server stops the query itself (and reports it);
            // otherwise the daemon's HTTP timeout is the limit.
            .timeout(Duration::from_secs(if server_limit {
                timeout + HTTP_SLACK_SECS
            } else {
                timeout
            }))
            .body(body)
            .send()
            .await
            .map_err(|e| self.http_err(e, timeout))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = read_capped(resp, MAX_ERROR_BYTES).await;
            return Err(self.err(if body.trim().is_empty() {
                format!("HTTP {status}")
            } else {
                body
            }));
        }

        let mut stream = resp.bytes_stream();
        let mut buf: Vec<u8> = Vec::new();
        let mut total = 0usize;
        let mut header: Vec<Vec<String>> = Vec::with_capacity(2);
        let mut rows: Vec<Vec<Value>> = Vec::new();
        let mut more = false;
        let mut done = false;
        let mut failure: Option<String> = None;

        'read: loop {
            let chunk = match stream.next().await {
                Some(Ok(c)) => c,
                Some(Err(e)) => {
                    if failure.is_some() {
                        break; // server closes the stream after writing an exception
                    }
                    return Err(self.http_err(e, timeout));
                }
                None => {
                    done = true;
                    break;
                }
            };
            total += chunk.len();
            if total > MAX_RESULT_BYTES {
                return Err(ProxyError::bad_request(format!(
                    "result is larger than {} MiB; add LIMIT, select fewer columns or aggregate",
                    MAX_RESULT_BYTES / 1024 / 1024
                )));
            }
            buf.extend_from_slice(&chunk);
            if let Some(f) = failure.as_mut() {
                f.push_str(&String::from_utf8_lossy(&chunk));
                if f.len() > MAX_ERROR_BYTES {
                    break;
                }
                continue;
            }
            while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = buf.drain(..=nl).collect();
                let line = &line[..line.len() - 1];
                if header.len() < 2 {
                    match serde_json::from_slice::<Vec<String>>(line) {
                        Ok(h) => header.push(h),
                        Err(_) => {
                            failure = Some(
                                String::from_utf8_lossy(line).into_owned() + "\n" + &String::from_utf8_lossy(&buf),
                            );
                            continue 'read;
                        }
                    }
                    continue;
                }
                match parse_row(line, &header[1]) {
                    Some(r) => rows.push(r),
                    None => {
                        failure =
                            Some(String::from_utf8_lossy(line).into_owned() + "\n" + &String::from_utf8_lossy(&buf));
                        continue 'read;
                    }
                }
                if let Some(n) = limit
                    && rows.len() as u64 > n
                {
                    rows.truncate(n as usize);
                    more = true;
                    break 'read; // dropping the response cancels the query on the server
                }
            }
        }
        if let Some(f) = failure {
            return Err(self.err(exception_text(&f)));
        }
        if done && !buf.is_empty() && !buf.iter().all(u8::is_ascii_whitespace) {
            return Err(self.err(exception_text(&String::from_utf8_lossy(&buf))));
        }
        let (names, types) = match header.len() {
            2 => (header.remove(0), header.remove(0)),
            0 => (vec![], vec![]), // statements without a result set
            _ => return Err(ProxyError::internal("incomplete result header from ClickHouse")),
        };
        Ok(Rows {
            columns: names.into_iter().zip(types).collect(),
            rows,
            more,
        })
    }

    fn http_err(&self, e: reqwest::Error, timeout: u64) -> ProxyError {
        if e.is_timeout() {
            return ProxyError::backend(format!("query timed out after {timeout}s"));
        }
        // Do not print the URL (it carries settings, not secrets, but keep errors short).
        let e = e.without_url();
        let mut msg = e.to_string();
        let mut src = std::error::Error::source(&e);
        while let Some(s) = src {
            msg.push_str(": ");
            msg.push_str(&s.to_string());
            src = s.source();
        }
        ProxyError::backend(redact(&format!("ClickHouse request failed: {msg}"), &self.secrets))
    }

    async fn table_functions(&self) -> &HashSet<String> {
        self.table_functions
            .get_or_init(|| async {
                match self
                    .fetch(
                        "SELECT name FROM system.table_functions",
                        None,
                        &BTreeMap::new(),
                        None,
                        AST_TIMEOUT_SECS,
                    )
                    .await
                {
                    Ok(r) => r
                        .rows
                        .into_iter()
                        .filter_map(|r| r.into_iter().next())
                        .filter_map(|v| v.as_str().map(str::to_ascii_lowercase))
                        .collect(),
                    // Static deny lists still apply.
                    Err(_) => HashSet::new(),
                }
            })
            .await
    }

    /// Both validation layers. Returns the statement to send.
    async fn validate(
        &self,
        sql: &str,
        db: Option<&str>,
        params: &BTreeMap<String, String>,
    ) -> Result<String, ProxyError> {
        let stmt = check_sql(sql).map_err(sql_err)?;
        let mode = self.mode().await?;
        // In Clause mode the tree is built from the exact text that will run (statement + our
        // SETTINGS), so it also proves the server parsed our SETTINGS as settings.
        let ast = self
            .fetch_at(mode, &format!("EXPLAIN AST {stmt}"), db, params, None, AST_TIMEOUT_SECS)
            .await?;
        let lines: Vec<String> = ast
            .rows
            .into_iter()
            .filter_map(|r| r.into_iter().next())
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        check_ast(&lines, self.table_functions().await).map_err(sql_err)?;
        if mode.via == Via::Clause && mode.level != 1 && !has_settings_node(&lines) {
            return Err(ProxyError::denied(
                "query rejected: the read-only SETTINGS clause appended by proxydb was not parsed as settings \
                 (does the query end with an incomplete clause?)",
            ));
        }
        Ok(stmt)
    }

    async fn run(&self, op: ChOp) -> Result<Output, ProxyError> {
        let none = BTreeMap::new();
        match op {
            ChOp::Databases => {
                let r = self.fetch(DATABASES_SQL, None, &none, None, self.timeout).await?;
                Ok(list(r.objects()))
            }
            ChOp::Tables { db } => {
                let params = BTreeMap::from([("db".to_string(), db)]);
                let r = self.fetch(TABLES_SQL, None, &params, None, self.timeout).await?;
                Ok(list(r.objects()))
            }
            ChOp::Describe { db, table } => {
                let params = BTreeMap::from([("db".to_string(), db.clone()), ("table".to_string(), table.clone())]);
                let mut info = self
                    .fetch(DESCRIBE_TABLE_SQL, None, &params, None, self.timeout)
                    .await?
                    .objects();
                if info.is_empty() {
                    return Err(ProxyError::bad_request(format!(
                        "table {db}.{table} not found (or not visible to the proxydb user)"
                    )));
                }
                let columns = self
                    .fetch(DESCRIBE_COLUMNS_SQL, None, &params, None, self.timeout)
                    .await?
                    .objects();
                let mut obj = info.remove(0);
                let n = columns.len();
                if let Value::Object(m) = &mut obj {
                    m.insert("columns".into(), Value::Array(columns));
                }
                Ok(Output {
                    data: obj,
                    notice: None,
                    count: Some(n),
                })
            }
            ChOp::Query(a) => self.query(a).await,
            ChOp::Explain(a) => self.explain(a).await,
        }
    }

    async fn query(&self, a: QueryArgs) -> Result<Output, ProxyError> {
        let timeout = self.effective_timeout(a.timeout)?;
        let stmt = self.validate(&a.sql, a.db.as_deref(), &a.params).await?;
        let r = self.fetch(&stmt, a.db.as_deref(), &a.params, a.limit, timeout).await?;
        let n = r.rows.len();
        let notice = r.more.then(|| {
            format!("showing the first {n} rows; more available — use -l/--limit N, --all, or add LIMIT/OFFSET")
        });
        Ok(Output {
            data: r.table(),
            notice,
            count: Some(n),
        })
    }

    async fn explain(&self, a: ExplainArgs) -> Result<Output, ProxyError> {
        let timeout = self.effective_timeout(a.timeout)?;
        let stmt = self.validate(&a.sql, a.db.as_deref(), &a.params).await?;
        let first = crate::lexer::tokenize(&stmt)
            .into_iter()
            .find(|t| t.kind.is_significant() && t.kind != crate::lexer::TokenType::OpeningRoundBracket)
            .map(|t| stmt[t.begin..t.end].to_ascii_uppercase())
            .unwrap_or_default();
        if !matches!(first.as_str(), "SELECT" | "WITH" | "FROM") {
            return Err(ProxyError::bad_request("explain takes a SELECT query"));
        }
        let r = self
            .fetch(
                &format!("{} {stmt}", a.kind.sql()),
                a.db.as_deref(),
                &a.params,
                None,
                timeout,
            )
            .await?;
        let n = r.rows.len();
        Ok(Output {
            data: r.table(),
            notice: None,
            count: Some(n),
        })
    }
}

fn sql_err(e: SqlError) -> ProxyError {
    match e {
        SqlError::Denied(m) => ProxyError::denied(m),
        SqlError::Invalid(m) => ProxyError::bad_request(m),
    }
}

fn list(items: Vec<Value>) -> Output {
    let n = items.len();
    Output {
        data: Value::Array(items),
        notice: None,
        count: Some(n),
    }
}

/// Parse one `JSONCompactEachRow` line. Values are kept exact without relying on output
/// settings (a read-only profile may forbid changing them): integers that do not fit 64 bits
/// (Int128/UInt256, ...) and all Decimals are returned as strings.
fn parse_row(line: &[u8], types: &[String]) -> Option<Vec<Value>> {
    let raw: Vec<&RawValue> = serde_json::from_slice(line).ok()?;
    raw.into_iter()
        .enumerate()
        .map(|(i, cell)| {
            let s = cell.get();
            let numeric = s.starts_with(|c: char| c == '-' || c.is_ascii_digit());
            let decimal = types.get(i).is_some_and(|t| t.contains("Decimal"));
            let digits = s.strip_prefix('-').unwrap_or(s);
            let big_int = !digits.is_empty()
                && digits.bytes().all(|b| b.is_ascii_digit())
                && s.parse::<i64>().is_err()
                && s.parse::<u64>().is_err();
            if numeric && (decimal || big_int) {
                Some(Value::String(s.to_string()))
            } else {
                serde_json::from_str(s).ok()
            }
        })
        .collect()
}

/// Extract `Code: N. DB::Exception: ...` from an error body or a mid-stream exception block
/// (`__exception__` / tag / message / `<len> <tag>` / `__exception__`).
fn exception_text(body: &str) -> String {
    match body.find("Code:") {
        Some(i) => body[i..].lines().next().unwrap_or("").trim().to_string(),
        None => body.trim().chars().take(2000).collect(),
    }
}

async fn read_capped(resp: reqwest::Response, cap: usize) -> String {
    let mut out = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(Ok(chunk)) = stream.next().await {
        out.extend_from_slice(&chunk);
        if out.len() >= cap {
            out.truncate(cap);
            break;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn redact(msg: &str, secrets: &[String]) -> String {
    let mut out = msg.to_string();
    for s in secrets {
        if !s.is_empty() {
            out = out.replace(s, "<redacted>");
        }
    }
    out
}

#[async_trait]
impl Connection for ClickHouseConnection {
    fn kind(&self) -> &'static str {
        crate::KIND
    }

    async fn health(&self) -> Result<(), ProxyError> {
        // Detects (and reports) how settings reach the server before the first real query.
        self.mode().await?;
        self.fetch("SELECT 1", None, &BTreeMap::new(), None, 10)
            .await
            .map(|_| ())
    }

    fn describe(&self, op: &Value) -> Option<QueryDescription> {
        let op: ChOp = serde_json::from_value(op.clone()).ok()?;
        let (db, query) = render(&op);
        Some(QueryDescription { db, query })
    }

    async fn execute(&self, op: Value) -> Result<Output, ProxyError> {
        let op: ChOp =
            serde_json::from_value(op).map_err(|e| ProxyError::bad_request(format!("invalid request: {e}")))?;
        self.run(op).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_keep_big_integers_exact() {
        let types: Vec<String> = [
            "UInt64",
            "Int8",
            "Int128",
            "Float64",
            "String",
            "Nullable(UInt8)",
            "Array(UInt8)",
            "Decimal(38, 20)",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let r = parse_row(
            br#"[18446744073709551615, -1, 170141183460469231731687303715884105727, 1.5, "x", null, [1,2], 1.23456789012345667586]"#,
            &types,
        )
        .unwrap();
        assert_eq!(r[0], serde_json::json!(18446744073709551615u64));
        assert_eq!(r[1], serde_json::json!(-1));
        assert_eq!(r[2], Value::String("170141183460469231731687303715884105727".into()));
        assert_eq!(r[3], serde_json::json!(1.5));
        assert_eq!(r[6], serde_json::json!([1, 2]));
        assert_eq!(r[7], Value::String("1.23456789012345667586".into()));
        assert!(parse_row(b"__exception__", &types).is_none());
    }

    #[test]
    fn exception_block() {
        let body = "\r\n__exception__\r\nabc\r\nCode: 159. DB::Exception: Timeout exceeded. (TIMEOUT_EXCEEDED)\r\n70 abc\r\n__exception__\r\n";
        assert_eq!(
            exception_text(body),
            "Code: 159. DB::Exception: Timeout exceeded. (TIMEOUT_EXCEEDED)"
        );
    }

    #[tokio::test]
    async fn uri_and_settings() {
        let s = |t: &str| toml::from_str::<toml::Table>(t).unwrap();
        let c = ClickHouseConnection::connect("https://u%40x:p%23w@host:8443/?database=app", s(""))
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(c.user, "u@x");
        assert_eq!(c.password, "p#w");
        assert_eq!(c.database.as_deref(), Some("app"));
        assert_eq!(c.base.as_str(), "https://host:8443/");
        assert_eq!((c.timeout, c.max_timeout), (60, 60));
        assert!(c.secrets.contains(&"p#w".to_string()));

        let c = ClickHouseConnection::connect("http://h:8123", s("timeout = 30\nmax_timeout = 600"))
            .await
            .unwrap();
        assert_eq!(c.user, "default");
        assert_eq!(c.effective_timeout(None).unwrap(), 30);
        assert_eq!(c.effective_timeout(Some(600)).unwrap(), 600);
        assert!(c.effective_timeout(Some(601)).is_err());

        for (uri, settings) in [
            ("clickhouse://h:9000", ""),
            ("http://h:8123/?readonly=0", ""),
            ("http://h:8123", "allow = ['a.*']"),
            ("http://h:8123", "mask = ['email']"),
            ("http://h:8123", "timeout = 60\nmax_timeout = 10"),
            ("http://h:8123", "bogus = 1"),
        ] {
            assert!(
                ClickHouseConnection::connect(uri, s(settings)).await.is_err(),
                "{uri} {settings}"
            );
        }
    }
}
