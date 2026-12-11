//! Read-only ClickHouse operations accepted by the daemon (shared by CLI and daemon).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Rows returned by `query` when no limit is given (same default as the Mongo backend).
pub const DEFAULT_ROWS: u64 = 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum ChOp {
    /// `system.databases`
    Databases,
    /// `system.tables` of one database
    Tables { db: String },
    /// Table metadata from `system.tables` + columns from `system.columns`
    Describe { db: String, table: String },
    /// Arbitrary read-only SQL
    Query(QueryArgs),
    /// `EXPLAIN <kind> <sql>`
    Explain(ExplainArgs),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryArgs {
    pub sql: String,
    /// Default database for unqualified table names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db: Option<String>,
    /// Query parameters: `{name:Type}` placeholders in the SQL.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, String>,
    /// Maximum rows to return; `None` = all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    /// Execution time limit in seconds (capped by the connection's `max_timeout`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExplainArgs {
    pub sql: String,
    #[serde(default)]
    pub kind: ExplainKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExplainKind {
    #[default]
    Plan,
    Pipeline,
    Syntax,
    Ast,
    Estimate,
    QueryTree,
}

impl ExplainKind {
    pub fn sql(self) -> &'static str {
        match self {
            ExplainKind::Plan => "EXPLAIN PLAN",
            ExplainKind::Pipeline => "EXPLAIN PIPELINE",
            ExplainKind::Syntax => "EXPLAIN SYNTAX",
            ExplainKind::Ast => "EXPLAIN AST",
            ExplainKind::Estimate => "EXPLAIN ESTIMATE",
            ExplainKind::QueryTree => "EXPLAIN QUERY TREE",
        }
    }
}

/// Render an operation as the SQL that the audit log records.
pub fn render(op: &ChOp) -> (Option<String>, String) {
    match op {
        ChOp::Databases => (None, DATABASES_SQL.to_string()),
        ChOp::Tables { db } => (Some(db.clone()), with_params(TABLES_SQL, [("db", db.as_str())])),
        ChOp::Describe { db, table } => (
            Some(db.clone()),
            with_params(DESCRIBE_COLUMNS_SQL, [("db", db.as_str()), ("table", table.as_str())]),
        ),
        ChOp::Query(a) => (
            a.db.clone(),
            with_params(&a.sql, a.params.iter().map(|(k, v)| (k.as_str(), v.as_str()))),
        ),
        ChOp::Explain(a) => (
            a.db.clone(),
            with_params(
                &format!("{} {}", a.kind.sql(), a.sql),
                a.params.iter().map(|(k, v)| (k.as_str(), v.as_str())),
            ),
        ),
    }
}

fn with_params<'a>(sql: &str, params: impl IntoIterator<Item = (&'a str, &'a str)>) -> String {
    let rendered: Vec<String> = params
        .into_iter()
        .map(|(k, v)| format!("{k}={}", serde_json::Value::String(v.to_string())))
        .collect();
    if rendered.is_empty() {
        sql.to_string()
    } else {
        format!("{sql} /* params: {} */", rendered.join(", "))
    }
}

pub const DATABASES_SQL: &str = "SELECT name, engine, comment FROM system.databases ORDER BY name";
pub const TABLES_SQL: &str = "SELECT name, engine, total_rows, total_bytes, comment FROM system.tables \
     WHERE database = {db:String} AND NOT is_temporary ORDER BY name";
pub const DESCRIBE_TABLE_SQL: &str = "SELECT database, name AS table, engine, partition_key, sorting_key, primary_key, \
     sampling_key, total_rows, total_bytes, comment FROM system.tables \
     WHERE database = {db:String} AND name = {table:String}";
pub const DESCRIBE_COLUMNS_SQL: &str = "SELECT name, type, default_kind, default_expression, comment, \
     is_in_partition_key, is_in_sorting_key, is_in_primary_key FROM system.columns \
     WHERE database = {db:String} AND table = {table:String} ORDER BY position";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_query_with_params() {
        let op = ChOp::Query(QueryArgs {
            sql: "SELECT * FROM t WHERE id = {id:UInt64}".into(),
            db: Some("app".into()),
            params: [("id".to_string(), "5".to_string())].into(),
            ..Default::default()
        });
        let (db, sql) = render(&op);
        assert_eq!(db.as_deref(), Some("app"));
        assert_eq!(sql, "SELECT * FROM t WHERE id = {id:UInt64} /* params: id=\"5\" */");
    }

    #[test]
    fn op_roundtrip() {
        let v = serde_json::json!({"op": "explain", "sql": "SELECT 1", "kind": "query_tree"});
        let op: ChOp = serde_json::from_value(v).unwrap();
        assert!(matches!(
            op,
            ChOp::Explain(ExplainArgs {
                kind: ExplainKind::QueryTree,
                ..
            })
        ));
        assert!(serde_json::from_value::<ChOp>(serde_json::json!({"op": "query", "sql": "x", "bogus": 1})).is_err());
    }
}
