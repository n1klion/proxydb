//! Schema inference from a sample of documents (field paths, types, frequency).
//! Only structure is reported, never values.

use std::collections::BTreeMap;

use bson::{Bson, Document};
use serde_json::{Value, json};

use crate::policy::MaskedFields;

#[derive(Default)]
struct Stat {
    count: usize,
    types: BTreeMap<&'static str, usize>,
}

pub fn infer(docs: &[Document], masked: &MaskedFields) -> Value {
    let mut stats: BTreeMap<String, Stat> = BTreeMap::new();
    for d in docs {
        walk_doc(d, "", &mut stats, 0);
    }
    let n = docs.len().max(1) as f64;
    let fields: Vec<Value> = stats
        .into_iter()
        .map(|(path, s)| {
            let mut f = json!({
                "path": path,
                "count": s.count,
                "types": s.types,
            });
            if !path.contains("[]") {
                f["presence"] = json!(((s.count as f64 / n) * 1000.0).round() / 1000.0);
            }
            if masked.touches_path(&path.replace("[]", "")).is_some() {
                f["masked"] = json!(true);
            }
            f
        })
        .collect();
    json!({ "sampled": docs.len(), "fields": fields })
}

fn walk_doc(d: &Document, prefix: &str, stats: &mut BTreeMap<String, Stat>, depth: usize) {
    if depth > 20 {
        return;
    }
    for (k, v) in d {
        let path = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{prefix}.{k}")
        };
        record(&path, v, stats, depth);
    }
}

fn record(path: &str, v: &Bson, stats: &mut BTreeMap<String, Stat>, depth: usize) {
    let s = stats.entry(path.to_string()).or_default();
    s.count += 1;
    *s.types.entry(type_name(v)).or_default() += 1;
    match v {
        Bson::Document(d) => walk_doc(d, path, stats, depth + 1),
        Bson::Array(items) => {
            let elem = format!("{path}[]");
            for item in items {
                record(&elem, item, stats, depth + 1);
            }
        }
        _ => {}
    }
}

fn type_name(v: &Bson) -> &'static str {
    match v {
        Bson::Double(_) => "double",
        Bson::String(_) => "string",
        Bson::Array(_) => "array",
        Bson::Document(_) => "object",
        Bson::Boolean(_) => "bool",
        Bson::Null => "null",
        Bson::RegularExpression(_) => "regex",
        Bson::JavaScriptCode(_) | Bson::JavaScriptCodeWithScope(_) => "javascript",
        Bson::Int32(_) => "int",
        Bson::Int64(_) => "long",
        Bson::Timestamp(_) => "timestamp",
        Bson::Binary(_) => "binData",
        Bson::ObjectId(_) => "objectId",
        Bson::DateTime(_) => "date",
        Bson::Symbol(_) => "symbol",
        Bson::Decimal128(_) => "decimal",
        Bson::Undefined => "undefined",
        Bson::MaxKey => "maxKey",
        Bson::MinKey => "minKey",
        Bson::DbPointer(_) => "dbPointer",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    #[test]
    fn infers_paths_and_types() {
        let docs = vec![
            doc! { "a": 1, "b": { "c": "x" }, "tags": ["t", 2] },
            doc! { "a": "s", "tags": [] },
        ];
        let v = infer(&docs, &MaskedFields::default());
        assert_eq!(v["sampled"], 2);
        let fields = v["fields"].as_array().unwrap();
        let a = fields.iter().find(|f| f["path"] == "a").unwrap();
        assert_eq!(a["types"], json!({"int": 1, "string": 1}));
        assert_eq!(a["presence"], json!(1.0));
        let bc = fields.iter().find(|f| f["path"] == "b.c").unwrap();
        assert_eq!(bc["presence"], json!(0.5));
        let t = fields.iter().find(|f| f["path"] == "tags[]").unwrap();
        assert_eq!(t["types"], json!({"int": 1, "string": 1}));
    }
}
