//! `proxydb ch` (alias `proxydb clickhouse`): read-only ClickHouse SQL.

use std::collections::BTreeMap;
use std::io::{Read, Write};

use clap::{Args, Subcommand, ValueEnum};
use proxydb_clickhouse::proto::{ChOp, DEFAULT_ROWS, ExplainArgs, ExplainKind, QueryArgs};
use proxydb_core::ProxyError;
use serde_json::Value;

pub const HELP: &str = "\
Examples:
  proxydb ch databases
  proxydb ch --conn analytics tables app
  proxydb ch describe app events
  proxydb ch query \"SELECT event, count() AS n FROM app.events GROUP BY event ORDER BY n DESC\" -l 10
  proxydb ch query \"SELECT * FROM events WHERE user_id = {uid:UInt64}\" -d app -p uid=42 --format table
  proxydb ch explain \"SELECT count() FROM app.events WHERE ts > now() - INTERVAL 1 DAY\" --kind estimate

Allowed: SELECT / WITH, SHOW, DESCRIBE, EXISTS, EXPLAIN — one statement per call.
Denied: INSERT, ALTER, DELETE, UPDATE, DROP, TRUNCATE, CREATE, RENAME, OPTIMIZE, SYSTEM, KILL, SET, GRANT,
INTO OUTFILE, FORMAT/SETTINGS clauses, and functions that read server files or reach other systems
(file, url, s3, remote, cluster, mysql, postgresql, executable, ...).
Every query runs with readonly=1 and a server-side time limit (max_execution_time).";

#[derive(Args)]
pub struct ChCli {
    /// Connection alias (see `proxydb connections`); default clickhouse connection if omitted
    #[arg(long, global = true, value_name = "ALIAS")]
    pub conn: Option<String>,
    #[command(subcommand)]
    pub command: ChCmd,
}

#[derive(Subcommand)]
pub enum ChCmd {
    /// List databases
    Databases,
    /// List tables of a database (engine, rows, bytes, comment)
    Tables { db: String },
    /// Table engine, keys, size and columns (types, defaults, comments)
    Describe { db: String, table: String },
    /// Run a read-only SQL query
    #[command(after_long_help = QUERY_HELP)]
    Query(QueryCli),
    /// Show the execution plan of a SELECT
    #[command(
        after_long_help = "Examples:\n  proxydb ch explain \"SELECT * FROM app.events WHERE id = 1\"\n  proxydb ch explain \"SELECT count() FROM app.events\" --kind pipeline\n  proxydb ch explain \"SELECT * FROM app.events WHERE ts > '2024-01-01'\" --kind estimate   # rows/marks to read\n\nOutput: plain text for plan/pipeline/syntax/ast/query-tree, JSON for estimate."
    )]
    Explain(ExplainCli),
}

const QUERY_HELP: &str = "\
Examples:
  proxydb ch query \"SELECT count() FROM app.events\"
  proxydb ch query \"SELECT * FROM events ORDER BY ts DESC\" -d app -l 50 --format table
  proxydb ch query \"SELECT * FROM app.users WHERE email = {email:String}\" -p email=a@b.c
  proxydb ch query @report.sql --all --format csv > report.csv
  cat report.sql | proxydb ch query - --timeout 300

Returns the first 20 rows by default (a note on stderr says when more exist);
use -l/--limit N, --all, or LIMIT/OFFSET in the SQL.
Formats: json (array of objects, default), jsonl, csv, tsv (with header), table (aligned text).
Large integers (Int128/UInt256) are returned as strings, Decimals as strings.";

#[derive(Args)]
pub struct QueryCli {
    /// SQL text, @file.sql, or - for stdin
    pub sql: String,
    /// Default database for unqualified table names
    #[arg(short, long, value_name = "DB")]
    pub db: Option<String>,
    /// Query parameter for a {name:Type} placeholder (repeatable)
    #[arg(short, long = "param", value_name = "NAME=VALUE")]
    pub params: Vec<String>,
    /// Maximum rows to return [default: 20]
    #[arg(short, long, conflicts_with = "all")]
    pub limit: Option<u64>,
    /// Return all rows
    #[arg(long)]
    pub all: bool,
    /// Output format
    #[arg(short, long, value_enum, default_value_t = Format::Json)]
    pub format: Format,
    /// Time limit in seconds [default: the connection's `timeout`; at most its `max_timeout`]
    #[arg(long, value_name = "SECS")]
    pub timeout: Option<u64>,
}

#[derive(Args)]
pub struct ExplainCli {
    /// SELECT query: SQL text, @file.sql, or - for stdin
    pub sql: String,
    #[arg(short, long, value_enum, default_value_t = KindArg::Plan)]
    pub kind: KindArg,
    #[arg(short, long, value_name = "DB")]
    pub db: Option<String>,
    #[arg(short, long = "param", value_name = "NAME=VALUE")]
    pub params: Vec<String>,
    #[arg(long, value_name = "SECS")]
    pub timeout: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Format {
    Json,
    Jsonl,
    Csv,
    Tsv,
    Table,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum KindArg {
    Plan,
    Pipeline,
    Syntax,
    Ast,
    Estimate,
    QueryTree,
}

impl From<KindArg> for ExplainKind {
    fn from(k: KindArg) -> Self {
        match k {
            KindArg::Plan => ExplainKind::Plan,
            KindArg::Pipeline => ExplainKind::Pipeline,
            KindArg::Syntax => ExplainKind::Syntax,
            KindArg::Ast => ExplainKind::Ast,
            KindArg::Estimate => ExplainKind::Estimate,
            KindArg::QueryTree => ExplainKind::QueryTree,
        }
    }
}

fn sql_arg(raw: &str) -> Result<String, ProxyError> {
    if raw == "-" {
        let mut s = String::new();
        std::io::stdin()
            .read_to_string(&mut s)
            .map_err(|e| ProxyError::bad_request(format!("cannot read SQL from stdin: {e}")))?;
        Ok(s)
    } else if let Some(path) = raw.strip_prefix('@') {
        std::fs::read_to_string(path).map_err(|e| ProxyError::bad_request(format!("cannot read {path}: {e}")))
    } else {
        Ok(raw.to_string())
    }
}

fn params(raw: &[String]) -> Result<BTreeMap<String, String>, ProxyError> {
    raw.iter()
        .map(|p| {
            p.split_once('=')
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .ok_or_else(|| ProxyError::bad_request(format!("--param {p:?}: expected NAME=VALUE")))
        })
        .collect()
}

/// Build the operation sent to the daemon.
pub fn op(cmd: &ChCmd) -> Result<ChOp, ProxyError> {
    Ok(match cmd {
        ChCmd::Databases => ChOp::Databases,
        ChCmd::Tables { db } => ChOp::Tables { db: db.clone() },
        ChCmd::Describe { db, table } => ChOp::Describe {
            db: db.clone(),
            table: table.clone(),
        },
        ChCmd::Query(q) => ChOp::Query(QueryArgs {
            sql: sql_arg(&q.sql)?,
            db: q.db.clone(),
            params: params(&q.params)?,
            limit: if q.all {
                None
            } else {
                Some(q.limit.unwrap_or(DEFAULT_ROWS))
            },
            timeout: q.timeout,
        }),
        ChCmd::Explain(e) => ChOp::Explain(ExplainArgs {
            sql: sql_arg(&e.sql)?,
            kind: e.kind.into(),
            db: e.db.clone(),
            params: params(&e.params)?,
            timeout: e.timeout,
        }),
    })
}

/// Print a daemon result. `query` results (`{columns, rows}`) are rendered in `--format`;
/// single-column EXPLAIN output is printed as plain text.
pub fn print(cmd: &ChCmd, data: &Value, pretty: bool) {
    let rendered = match cmd {
        ChCmd::Query(q) => table_parts(data).map(|(cols, rows)| render(q.format, &cols, rows, pretty)),
        ChCmd::Explain(_) => table_parts(data).map(|(cols, rows)| {
            if cols.len() == 1 {
                render_lines(rows)
            } else {
                render(Format::Json, &cols, rows, pretty)
            }
        }),
        _ => None,
    };
    match rendered {
        Some(text) => {
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(text.as_bytes());
        }
        None => crate::print_json(data, pretty),
    }
}

fn table_parts(data: &Value) -> Option<(Vec<String>, &Vec<Value>)> {
    let cols = data
        .get("columns")?
        .as_array()?
        .iter()
        .map(|c| c.get("name").and_then(Value::as_str).unwrap_or("").to_string())
        .collect();
    Some((cols, data.get("rows")?.as_array()?))
}

fn render_lines(rows: &[Value]) -> String {
    let mut out = String::new();
    for r in rows {
        out.push_str(&cell_text(r.get(0).unwrap_or(&Value::Null)));
        out.push('\n');
    }
    out
}

fn row_cells(row: &Value) -> &[Value] {
    row.as_array().map(Vec::as_slice).unwrap_or(&[])
}

/// Scalar as text; nested values as compact JSON.
fn cell_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

pub fn render(format: Format, cols: &[String], rows: &[Value], pretty: bool) -> String {
    let mut out = String::new();
    match format {
        Format::Json | Format::Jsonl => {
            let objects: Vec<Value> = rows
                .iter()
                .map(|r| {
                    Value::Object(
                        cols.iter()
                            .cloned()
                            .zip(row_cells(r).iter().cloned())
                            .collect::<serde_json::Map<_, _>>(),
                    )
                })
                .collect();
            if format == Format::Json {
                let s = if pretty {
                    serde_json::to_string_pretty(&objects)
                } else {
                    serde_json::to_string(&objects)
                };
                out.push_str(&s.unwrap_or_default());
                out.push('\n');
            } else {
                for o in objects {
                    out.push_str(&o.to_string());
                    out.push('\n');
                }
            }
        }
        Format::Csv => {
            let line = |cells: Vec<String>| cells.iter().map(|c| csv_field(c)).collect::<Vec<_>>().join(",");
            out.push_str(&line(cols.to_vec()));
            out.push('\n');
            for r in rows {
                out.push_str(&line(row_cells(r).iter().map(cell_text).collect()));
                out.push('\n');
            }
        }
        Format::Tsv => {
            out.push_str(&cols.iter().map(|c| tsv_field(c)).collect::<Vec<_>>().join("\t"));
            out.push('\n');
            for r in rows {
                let cells: Vec<String> = row_cells(r)
                    .iter()
                    .map(|v| {
                        if v.is_null() {
                            "\\N".to_string()
                        } else {
                            tsv_field(&cell_text(v))
                        }
                    })
                    .collect();
                out.push_str(&cells.join("\t"));
                out.push('\n');
            }
        }
        Format::Table => {
            let body: Vec<Vec<String>> = rows
                .iter()
                .map(|r| {
                    row_cells(r)
                        .iter()
                        .map(|v| {
                            if v.is_null() {
                                "NULL".to_string()
                            } else {
                                cell_text(v).replace('\n', "\\n")
                            }
                        })
                        .collect()
                })
                .collect();
            let mut widths: Vec<usize> = cols.iter().map(|c| c.chars().count()).collect();
            for r in &body {
                for (i, c) in r.iter().enumerate() {
                    if let Some(w) = widths.get_mut(i) {
                        *w = (*w).max(c.chars().count());
                    }
                }
            }
            let fmt_row = |cells: &[String]| {
                let parts: Vec<String> = cells
                    .iter()
                    .zip(&widths)
                    .map(|(c, w)| format!("{c}{}", " ".repeat(w - c.chars().count())))
                    .collect();
                format!("│ {} │\n", parts.join(" │ "))
            };
            let rule = |l: &str, m: &str, r: &str| {
                format!(
                    "{l}{}{r}\n",
                    widths.iter().map(|w| "─".repeat(w + 2)).collect::<Vec<_>>().join(m)
                )
            };
            out.push_str(&rule("┌", "┬", "┐"));
            out.push_str(&fmt_row(cols));
            out.push_str(&rule("├", "┼", "┤"));
            for r in &body {
                out.push_str(&fmt_row(r));
            }
            out.push_str(&rule("└", "┴", "┘"));
        }
    }
    out
}

fn csv_field(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

fn tsv_field(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample() -> (Vec<String>, Vec<Value>) {
        (
            vec!["id".into(), "name".into(), "tags".into()],
            vec![json!([1, "a,b", ["x"]]), json!([2, null, []])],
        )
    }

    #[test]
    fn formats() {
        let (c, r) = sample();
        assert_eq!(
            render(Format::Json, &c, &r, false),
            "[{\"id\":1,\"name\":\"a,b\",\"tags\":[\"x\"]},{\"id\":2,\"name\":null,\"tags\":[]}]\n"
        );
        assert_eq!(
            render(Format::Csv, &c, &r, false),
            "id,name,tags\n1,\"a,b\",\"[\"\"x\"\"]\"\n2,,[]\n"
        );
        assert_eq!(
            render(Format::Tsv, &c, &r, false),
            "id\tname\ttags\n1\ta,b\t[\"x\"]\n2\t\\N\t[]\n"
        );
        let t = render(Format::Table, &c, &r, false);
        assert!(t.contains("│ 1  │ a,b  │ [\"x\"] │"), "{t}");
        assert!(t.contains("│ 2  │ NULL │ []    │"), "{t}");
    }

    #[test]
    fn params_parse() {
        let p = params(&["a=1".into(), "b=x=y".into()]).unwrap();
        assert_eq!(p["b"], "x=y");
        assert!(params(&["oops".into()]).is_err());
    }
}
