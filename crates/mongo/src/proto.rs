//! Read-only MongoDB operations accepted by the daemon.
//!
//! Filters, projections, pipelines etc. are MongoDB Extended JSON values
//! (e.g. `{"_id": {"$oid": "..."}}`, `{"$date": "2024-01-01T00:00:00Z"}`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Number of documents returned by `find`/`aggregate` when no limit is given,
/// same as mongosh's default batch size.
pub const DEFAULT_BATCH: u64 = 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum MongoOp {
    ListDatabases,
    ListCollections { db: String },
    ListIndexes { db: String, coll: String },
    Stats { db: String, coll: String },
    Schema { db: String, coll: String, sample: u32 },
    Find(FindArgs),
    FindOne(FindOneArgs),
    Count(CountArgs),
    Distinct(DistinctArgs),
    Aggregate(AggregateArgs),
    Explain(ExplainArgs),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FindArgs {
    pub db: String,
    pub coll: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projection: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip: Option<u64>,
    /// Maximum number of documents to return; `None` = all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_time_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FindOneArgs {
    pub db: String,
    pub coll: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projection: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_time_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CountArgs {
    pub db: String,
    pub coll: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<Value>,
    /// Use collection metadata (fast, ignores filter).
    #[serde(default)]
    pub estimated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_time_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DistinctArgs {
    pub db: String,
    pub coll: String,
    pub field: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_time_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AggregateArgs {
    pub db: String,
    pub coll: String,
    pub pipeline: Value,
    /// Maximum number of documents to return; `None` = all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    #[serde(default)]
    pub allow_disk_use: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_time_ms: Option<u64>,
}

/// Streamed dump of one collection (sent as `Request::Export`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportArgs {
    pub db: String,
    pub coll: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<Value>,
    /// Maximum number of documents; `None` = all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum Verbosity {
    #[default]
    QueryPlanner,
    ExecutionStats,
    AllPlansExecution,
}

impl Verbosity {
    pub fn as_str(self) -> &'static str {
        match self {
            Verbosity::QueryPlanner => "queryPlanner",
            Verbosity::ExecutionStats => "executionStats",
            Verbosity::AllPlansExecution => "allPlansExecution",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExplainArgs {
    #[serde(default)]
    pub verbosity: Verbosity,
    pub target: ExplainTarget,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ExplainTarget {
    Find(FindArgs),
    Aggregate(AggregateArgs),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let op = MongoOp::Find(FindArgs {
            db: "app".into(),
            coll: "users".into(),
            filter: Some(serde_json::json!({"age": {"$gt": 1}})),
            limit: Some(20),
            ..Default::default()
        });
        let v = serde_json::to_value(&op).unwrap();
        assert_eq!(v["op"], "find");
        assert_eq!(v["limit"], 20);
        let back: MongoOp = serde_json::from_value(v).unwrap();
        assert!(matches!(back, MongoOp::Find(_)));
    }

    #[test]
    fn unknown_ops_rejected() {
        for op in ["delete_many", "insert_one", "update_one", "drop", "run_command"] {
            let v = serde_json::json!({"op": op, "db": "a", "coll": "b"});
            assert!(serde_json::from_value::<MongoOp>(v).is_err(), "{op} must be rejected");
        }
    }
}
