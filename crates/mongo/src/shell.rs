//! Rendering of operations as mongosh commands, for the audit log.
//!
//! The output shows what is sent to the server, in a form that can be pasted
//! into mongosh after `use <db>`: Extended JSON wrappers become shell
//! constructors (`ObjectId(...)`, `ISODate(...)`, ...).

use serde_json::Value;

use crate::proto::{AggregateArgs, CountArgs, DistinctArgs, ExplainTarget, FindArgs, MongoOp};

/// Database the operation runs against (if any) and the mongosh command.
pub fn render(op: &MongoOp) -> (Option<String>, String) {
    match op {
        MongoOp::ListDatabases => (None, "show dbs".into()),
        MongoOp::ListCollections { db } => (Some(db.clone()), "show collections".into()),
        MongoOp::ListIndexes { db, coll } => (Some(db.clone()), format!("{}.getIndexes()", coll_ref(coll))),
        MongoOp::Stats { db, coll } => (
            Some(db.clone()),
            format!("{}.aggregate([{{$collStats: {{storageStats: {{}}}}}}])", coll_ref(coll)),
        ),
        MongoOp::Schema { db, coll, sample } => (
            Some(db.clone()),
            format!("{}.aggregate([{{$sample: {{size: {sample}}}}}])", coll_ref(coll)),
        ),
        MongoOp::Find(a) => (Some(a.db.clone()), find(a)),
        MongoOp::FindOne(a) => {
            let f = FindArgs {
                db: a.db.clone(),
                coll: a.coll.clone(),
                filter: a.filter.clone(),
                projection: a.projection.clone(),
                sort: a.sort.clone(),
                skip: a.skip,
                limit: Some(1),
                max_time_ms: a.max_time_ms,
                hint: None,
            };
            (Some(a.db.clone()), find(&f))
        }
        MongoOp::Count(a) => (Some(a.db.clone()), count(a)),
        MongoOp::Distinct(a) => (Some(a.db.clone()), distinct(a)),
        MongoOp::Aggregate(a) => (Some(a.db.clone()), aggregate(a)),
        MongoOp::Explain(e) => {
            let v = e.verbosity.as_str();
            match &e.target {
                ExplainTarget::Find(f) => (Some(f.db.clone()), format!("{}.explain(\"{v}\")", find(f))),
                ExplainTarget::Aggregate(a) => {
                    let q = aggregate(a);
                    let coll = coll_ref(&a.coll);
                    let rest = q.strip_prefix(&coll).unwrap_or(&q);
                    (Some(a.db.clone()), format!("{coll}.explain(\"{v}\"){rest}"))
                }
            }
        }
    }
}

/// mongosh form of a dump: the find that streams the collection.
pub fn render_export(a: &crate::proto::ExportArgs) -> (Option<String>, String) {
    let f = FindArgs {
        db: a.db.clone(),
        coll: a.coll.clone(),
        filter: a.filter.clone(),
        limit: a.limit,
        ..Default::default()
    };
    (Some(a.db.clone()), find(&f))
}

fn find(a: &FindArgs) -> String {
    let mut s = format!(
        "{}.find({}",
        coll_ref(&a.coll),
        a.filter.as_ref().map_or("{}".into(), js)
    );
    if let Some(p) = &a.projection {
        s += &format!(", {}", js(p));
    }
    s.push(')');
    if let Some(v) = &a.sort {
        s += &format!(".sort({})", js(v));
    }
    if let Some(v) = a.skip {
        s += &format!(".skip({v})");
    }
    if let Some(v) = a.limit {
        s += &format!(".limit({v})");
    }
    if let Some(v) = &a.hint {
        s += &format!(".hint({})", js(v));
    }
    if let Some(v) = a.max_time_ms {
        s += &format!(".maxTimeMS({v})");
    }
    s
}

fn count(a: &CountArgs) -> String {
    let mut s = if a.estimated {
        format!("{}.estimatedDocumentCount(", coll_ref(&a.coll))
    } else {
        format!(
            "{}.countDocuments({}",
            coll_ref(&a.coll),
            a.filter.as_ref().map_or("{}".into(), js)
        )
    };
    if let Some(ms) = a.max_time_ms {
        s += &format!("{}{{maxTimeMS: {ms}}}", if a.estimated { "" } else { ", " });
    }
    s.push(')');
    s
}

fn distinct(a: &DistinctArgs) -> String {
    let mut s = format!("{}.distinct({}", coll_ref(&a.coll), js(&Value::String(a.field.clone())));
    if let Some(f) = &a.filter {
        s += &format!(", {}", js(f));
    }
    if let Some(ms) = a.max_time_ms {
        if a.filter.is_none() {
            s += ", {}";
        }
        s += &format!(", {{maxTimeMS: {ms}}}");
    }
    s.push(')');
    s
}

fn aggregate(a: &AggregateArgs) -> String {
    let mut opts = Vec::new();
    if a.allow_disk_use {
        opts.push("allowDiskUse: true".to_string());
    }
    if let Some(h) = &a.hint {
        opts.push(format!("hint: {}", js(h)));
    }
    if let Some(ms) = a.max_time_ms {
        opts.push(format!("maxTimeMS: {ms}"));
    }
    let mut s = format!("{}.aggregate({}", coll_ref(&a.coll), js(&a.pipeline));
    if !opts.is_empty() {
        s += &format!(", {{{}}}", opts.join(", "));
    }
    s.push(')');
    s
}

fn coll_ref(coll: &str) -> String {
    let ident = coll.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && coll.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if ident
        && !matches!(
            coll,
            "getCollection" | "getSiblingDB" | "runCommand" | "stats" | "aggregate"
        )
    {
        format!("db.{coll}")
    } else {
        format!("db.getCollection({})", js(&Value::String(coll.into())))
    }
}

/// Render a JSON value as a mongosh literal, converting Extended JSON wrappers.
pub fn js(v: &Value) -> String {
    let mut out = String::new();
    write_js(v, &mut out);
    out
}

fn write_js(v: &Value, out: &mut String) {
    match v {
        Value::Object(map) => {
            if let Some(s) = ejson_constructor(map) {
                out.push_str(&s);
                return;
            }
            out.push('{');
            for (i, (k, val)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_default());
                out.push_str(": ");
                write_js(val, out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_js(item, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

fn ejson_constructor(map: &serde_json::Map<String, Value>) -> Option<String> {
    let q = |s: &str| serde_json::to_string(s).unwrap_or_default();
    if map.len() != 1 {
        return None;
    }
    let (k, v) = map.iter().next()?;
    Some(match (k.as_str(), v) {
        ("$oid", Value::String(s)) => format!("ObjectId({})", q(s)),
        ("$date", Value::String(s)) => format!("ISODate({})", q(s)),
        ("$date", Value::Object(m)) => match m.get("$numberLong") {
            Some(Value::String(n)) => format!("new Date({n})"),
            _ => return None,
        },
        ("$date", Value::Number(n)) => format!("new Date({n})"),
        ("$numberLong", Value::String(s)) => format!("NumberLong({})", q(s)),
        ("$numberInt", Value::String(s)) => format!("NumberInt({})", q(s)),
        ("$numberDecimal", Value::String(s)) => format!("NumberDecimal({})", q(s)),
        ("$numberDouble", Value::String(s)) => s.clone(),
        ("$uuid", Value::String(s)) => format!("UUID({})", q(s)),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::*;
    use serde_json::json;

    fn op(v: Value) -> MongoOp {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn find_renders_like_mongosh() {
        let (db, q) = render(&op(json!({
            "op": "find", "db": "app", "coll": "products",
            "filter": {"code": {"$in": ["usdt", "usdc"]}, "_id": {"$oid": "65a1f0c2e4b0a1b2c3d4e5f6"}},
            "projection": {"_id": 0, "code": 1},
            "sort": {"position": 1, "code": -1},
            "skip": 5, "limit": 20
        })));
        assert_eq!(db.as_deref(), Some("app"));
        assert_eq!(
            q,
            r#"db.products.find({"code": {"$in": ["usdt", "usdc"]}, "_id": ObjectId("65a1f0c2e4b0a1b2c3d4e5f6")}, {"_id": 0, "code": 1}).sort({"position": 1, "code": -1}).skip(5).limit(20)"#
        );
    }

    #[test]
    fn other_ops() {
        let r = |v| render(&op(v)).1;
        assert_eq!(r(json!({"op": "list_databases"})), "show dbs");
        assert_eq!(r(json!({"op": "list_collections", "db": "a"})), "show collections");
        assert_eq!(
            r(
                json!({"op": "count", "db": "a", "coll": "o", "filter": {"at": {"$gte": {"$date": "2024-01-01T00:00:00Z"}}}})
            ),
            r#"db.o.countDocuments({"at": {"$gte": ISODate("2024-01-01T00:00:00Z")}})"#
        );
        assert_eq!(
            r(json!({"op": "count", "db": "a", "coll": "o", "estimated": true})),
            "db.o.estimatedDocumentCount()"
        );
        assert_eq!(
            r(json!({"op": "distinct", "db": "a", "coll": "o", "field": "status"})),
            r#"db.o.distinct("status")"#
        );
        assert_eq!(
            r(
                json!({"op": "aggregate", "db": "a", "coll": "my-orders", "pipeline": [{"$match": {"x": 1}}], "limit": 20, "allow_disk_use": true})
            ),
            r#"db.getCollection("my-orders").aggregate([{"$match": {"x": 1}}], {allowDiskUse: true})"#
        );
        assert_eq!(
            r(
                json!({"op": "explain", "verbosity": "executionStats", "target": {"op": "aggregate", "db": "a", "coll": "o", "pipeline": []}})
            ),
            r#"db.o.explain("executionStats").aggregate([])"#
        );
        assert_eq!(
            r(json!({"op": "find_one", "db": "a", "coll": "u", "filter": {"n": 1}})),
            r#"db.u.find({"n": 1}).limit(1)"#
        );
    }
}
