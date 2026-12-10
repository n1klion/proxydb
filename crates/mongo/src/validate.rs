//! Validation of client-supplied filters, projections and pipelines.
//!
//! Layers:
//! 1. Only typed read operations exist at all (see [`crate::proto::MongoOp`]).
//! 2. Server-side JavaScript (`$where`, `$function`, `$accumulator`) is rejected anywhere.
//! 3. Aggregation stages are checked against an allowlist (`$out`/`$merge` rejected),
//!    recursively through `$lookup`, `$unionWith`, `$facet`, `$graphLookup`; every
//!    referenced collection is checked against the namespace allowlist.
//! 4. When masking is active, queries must not reference masked fields.

use bson::{Bson, Document};
use proxydb_core::ProxyError;
use serde_json::Value;

use crate::policy::{MaskedFields, Ns, Policy};

/// Stages that only read data.
pub const ALLOWED_STAGES: &[&str] = &[
    "$addFields",
    "$bucket",
    "$bucketAuto",
    "$collStats",
    "$count",
    "$densify",
    "$facet",
    "$fill",
    "$geoNear",
    "$graphLookup",
    "$group",
    "$indexStats",
    "$limit",
    "$lookup",
    "$match",
    "$project",
    "$redact",
    "$replaceRoot",
    "$replaceWith",
    "$sample",
    "$search",
    "$searchMeta",
    "$set",
    "$setWindowFields",
    "$skip",
    "$sort",
    "$sortByCount",
    "$unionWith",
    "$unset",
    "$unwind",
    "$vectorSearch",
];

/// Stages that write data.
const WRITE_STAGES: &[&str] = &["$out", "$merge"];

/// Operators that execute server-side JavaScript.
const JS_OPERATORS: &[&str] = &["$where", "$function", "$accumulator"];

/// Full-text search operators/stages: they can probe masked fields through text indexes.
const TEXT_SEARCH: &[&str] = &["$text", "$search", "$searchMeta", "$vectorSearch"];

/// Keys whose string value is a field name (not a `$`-prefixed path).
const FIELD_NAME_KEYS: &[&str] = &[
    "localField",
    "foreignField",
    "connectFromField",
    "connectToField",
    "field",
    "key",
];

/// Operators that address a field by (possibly computed) name.
const FIELD_ACCESS_OPS: &[&str] = &["$getField", "$setField", "$unsetField"];

const MAX_DEPTH: usize = 100;

/// Parse an Extended JSON value into a BSON document.
pub fn to_document(value: &Value, what: &str) -> Result<Document, ProxyError> {
    match to_bson(value, what)? {
        Bson::Document(d) => Ok(d),
        other => Err(ProxyError::bad_request(format!(
            "{what} must be a JSON object, got {}",
            type_name(&other)
        ))),
    }
}

pub fn opt_document(value: &Option<Value>, what: &str) -> Result<Option<Document>, ProxyError> {
    value.as_ref().map(|v| to_document(v, what)).transpose()
}

/// Parse an Extended JSON array into a list of pipeline stages.
pub fn to_pipeline(value: &Value) -> Result<Vec<Document>, ProxyError> {
    let Bson::Array(items) = to_bson(value, "pipeline")? else {
        return Err(ProxyError::bad_request("pipeline must be a JSON array of stages"));
    };
    items
        .into_iter()
        .enumerate()
        .map(|(i, b)| match b {
            Bson::Document(d) => Ok(d),
            other => Err(ProxyError::bad_request(format!(
                "pipeline stage #{i} must be an object, got {}",
                type_name(&other)
            ))),
        })
        .collect()
}

fn to_bson(value: &Value, what: &str) -> Result<Bson, ProxyError> {
    Bson::try_from(value.clone()).map_err(|e| ProxyError::bad_request(format!("{what}: invalid Extended JSON: {e}")))
}

fn type_name(b: &Bson) -> &'static str {
    match b {
        Bson::Document(_) => "object",
        Bson::Array(_) => "array",
        Bson::String(_) => "string",
        Bson::Null => "null",
        Bson::Boolean(_) => "bool",
        _ => "scalar",
    }
}

/// Reject server-side JavaScript anywhere in a value.
pub fn check_no_js(b: &Bson) -> Result<(), ProxyError> {
    walk_keys(b, 0, &mut |key| {
        if JS_OPERATORS.contains(&key) {
            Err(ProxyError::denied(format!(
                "{key} executes server-side JavaScript and is not allowed; use query/aggregation operators instead"
            )))
        } else {
            Ok(())
        }
    })
}

fn walk_keys(b: &Bson, depth: usize, f: &mut dyn FnMut(&str) -> Result<(), ProxyError>) -> Result<(), ProxyError> {
    if depth > MAX_DEPTH {
        return Err(ProxyError::bad_request("query is nested too deeply"));
    }
    match b {
        Bson::Document(d) => {
            for (k, v) in d {
                f(k)?;
                walk_keys(v, depth + 1, f)?;
            }
        }
        Bson::Array(a) => {
            for v in a {
                walk_keys(v, depth + 1, f)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Validate pipeline stages and return every namespace it reads besides `db.<main coll>`.
pub fn check_pipeline(policy: &Policy, db: &str, pipeline: &[Document]) -> Result<Vec<Ns>, ProxyError> {
    let mut touched = Vec::new();
    walk_pipeline(db, pipeline, 0, &mut touched)?;
    for ns in &touched {
        policy.check_ns(ns)?;
    }
    let as_bson = Bson::Array(pipeline.iter().cloned().map(Bson::Document).collect());
    check_no_js(&as_bson)?;
    Ok(touched)
}

fn walk_pipeline(db: &str, stages: &[Document], depth: usize, touched: &mut Vec<Ns>) -> Result<(), ProxyError> {
    if depth > 20 {
        return Err(ProxyError::bad_request("pipelines are nested too deeply"));
    }
    for (i, stage) in stages.iter().enumerate() {
        if stage.len() != 1 {
            return Err(ProxyError::bad_request(format!(
                "pipeline stage #{i} must have exactly one key (the stage name), got {}",
                stage.len()
            )));
        }
        let (name, spec) = stage.iter().next().expect("len checked");
        if WRITE_STAGES.contains(&name.as_str()) {
            return Err(ProxyError::denied(format!(
                "stage {name} writes data and is not allowed: this proxy is read-only"
            )));
        }
        if !ALLOWED_STAGES.contains(&name.as_str()) {
            return Err(ProxyError::denied(format!(
                "stage {name} is not allowed. Allowed stages: {}",
                ALLOWED_STAGES.join(", ")
            )));
        }
        match name.as_str() {
            "$lookup" => {
                let spec = stage_doc(name, spec)?;
                if let Some(from) = spec.get("from") {
                    touched.push(foreign_ns(db, name, from)?);
                }
                if let Some(p) = spec.get("pipeline") {
                    walk_pipeline(db, &sub_pipeline(name, p)?, depth + 1, touched)?;
                }
            }
            "$graphLookup" => {
                let spec = stage_doc(name, spec)?;
                let from = spec
                    .get("from")
                    .ok_or_else(|| ProxyError::bad_request("$graphLookup requires `from`"))?;
                touched.push(foreign_ns(db, name, from)?);
            }
            "$unionWith" => match spec {
                Bson::String(coll) => touched.push(Ns::new(db, coll.clone())),
                Bson::Document(d) => {
                    if let Some(coll) = d.get("coll") {
                        touched.push(foreign_ns(db, name, coll)?);
                    }
                    if let Some(p) = d.get("pipeline") {
                        walk_pipeline(db, &sub_pipeline(name, p)?, depth + 1, touched)?;
                    }
                }
                _ => return Err(ProxyError::bad_request("$unionWith expects a string or an object")),
            },
            "$facet" => {
                for (_, p) in stage_doc(name, spec)? {
                    walk_pipeline(db, &sub_pipeline(name, p)?, depth + 1, touched)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn stage_doc<'a>(name: &str, spec: &'a Bson) -> Result<&'a Document, ProxyError> {
    spec.as_document()
        .ok_or_else(|| ProxyError::bad_request(format!("{name} expects an object")))
}

fn sub_pipeline(name: &str, p: &Bson) -> Result<Vec<Document>, ProxyError> {
    let arr = p
        .as_array()
        .ok_or_else(|| ProxyError::bad_request(format!("{name}: pipeline must be an array")))?;
    arr.iter()
        .map(|s| {
            s.as_document()
                .cloned()
                .ok_or_else(|| ProxyError::bad_request(format!("{name}: pipeline stages must be objects")))
        })
        .collect()
}

fn foreign_ns(db: &str, stage: &str, from: &Bson) -> Result<Ns, ProxyError> {
    match from {
        Bson::String(c) => Ok(Ns::new(db, c.clone())),
        Bson::Document(d) => {
            let other_db = d.get_str("db").unwrap_or(db);
            let coll = d
                .get_str("coll")
                .map_err(|_| ProxyError::bad_request(format!("{stage}: `from.coll` must be a string")))?;
            Ok(Ns::new(other_db, coll))
        }
        _ => Err(ProxyError::bad_request(format!(
            "{stage}: `from` must be a collection name"
        ))),
    }
}

/// Reject any reference to a masked field (paths, keys, field-name arguments),
/// whole-document variables and key/value introspection that could leak them.
pub fn check_masked_refs(masked: &MaskedFields, b: &Bson) -> Result<(), ProxyError> {
    if masked.is_empty() {
        return Ok(());
    }
    refs(masked, b, None, 0)
}

/// Check a projection: plain inclusions/exclusions (`{"email": 1}`) of masked fields
/// are fine because their values are masked in the output; computed fields are checked.
pub fn check_masked_projection(masked: &MaskedFields, projection: &Document) -> Result<(), ProxyError> {
    if masked.is_empty() {
        return Ok(());
    }
    for (k, v) in projection {
        if is_inclusion_flag(v) {
            continue;
        }
        check_masked_path(masked, k)?;
        refs(masked, v, Some(k), 1)?;
    }
    Ok(())
}

fn is_inclusion_flag(v: &Bson) -> bool {
    matches!(v, Bson::Boolean(_) | Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_))
}

/// Check a bare field path such as the `distinct` field.
pub fn check_masked_path(masked: &MaskedFields, path: &str) -> Result<(), ProxyError> {
    match masked.touches_path(path) {
        Some(f) => Err(masked_err(&f)),
        None => Ok(()),
    }
}

fn masked_err(field: &str) -> ProxyError {
    ProxyError::denied(format!(
        "field `{field}` is masked on this connection and cannot be used in queries (its values are returned as \"***\")"
    ))
}

fn refs(m: &MaskedFields, b: &Bson, ctx: Option<&str>, depth: usize) -> Result<(), ProxyError> {
    if depth > MAX_DEPTH {
        return Err(ProxyError::bad_request("query is nested too deeply"));
    }
    match b {
        Bson::Document(d) => {
            for (k, v) in d {
                if k.starts_with('$') {
                    if k == "$objectToArray" {
                        return Err(ProxyError::denied(
                            "$objectToArray is not allowed on connections with masked fields",
                        ));
                    }
                    if TEXT_SEARCH.contains(&k.as_str()) {
                        return Err(ProxyError::denied(format!(
                            "{k} is not allowed on connections with masked fields"
                        )));
                    }
                    if FIELD_ACCESS_OPS.contains(&k.as_str()) {
                        check_field_access(m, k, v)?;
                    }
                    if k == "$project"
                        && let Bson::Document(p) = v
                    {
                        check_masked_projection(m, p)?;
                        continue;
                    }
                } else {
                    check_masked_path(m, k)?;
                }
                refs(m, v, Some(k), depth + 1)?;
            }
        }
        Bson::Array(a) => {
            for v in a {
                refs(m, v, ctx, depth + 1)?;
            }
        }
        Bson::String(s) => {
            if let Some(var) = s.strip_prefix("$$") {
                let (name, rest) = var.split_once('.').unwrap_or((var, ""));
                if name == "ROOT" || name == "CURRENT" {
                    return Err(ProxyError::denied(format!(
                        "{s} (whole-document access) is not allowed on connections with masked fields; reference fields explicitly"
                    )));
                }
                check_masked_path(m, rest)?;
            } else if let Some(path) = s.strip_prefix('$') {
                check_masked_path(m, path)?;
            } else if ctx.is_some_and(|c| FIELD_NAME_KEYS.contains(&c)) {
                check_masked_path(m, s)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn check_field_access(m: &MaskedFields, op: &str, v: &Bson) -> Result<(), ProxyError> {
    let field = match v {
        Bson::String(s) => Some(s),
        Bson::Document(d) => match d.get("field") {
            Some(Bson::String(s)) => Some(s),
            Some(Bson::Document(lit)) if lit.len() == 1 => match lit.get("$literal") {
                Some(Bson::String(s)) => Some(s),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    };
    match field {
        Some(f) if m.contains(f) => Err(masked_err(f)),
        Some(_) => Ok(()),
        None => Err(ProxyError::denied(format!(
            "{op} requires a literal string field name on connections with masked fields"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::MongoSettings;
    use serde_json::json;

    fn policy(src: &str) -> Policy {
        Policy::from_settings(toml::from_str::<MongoSettings>(src).unwrap()).unwrap()
    }

    fn pipeline(v: Value) -> Vec<Document> {
        to_pipeline(&v).unwrap()
    }

    fn denied<T: std::fmt::Debug>(r: Result<T, ProxyError>) -> String {
        let e = r.expect_err("expected an error");
        assert_eq!(e.kind, proxydb_core::ErrorKind::Denied, "{e}");
        e.message
    }

    #[test]
    fn extended_json_parsing() {
        let d = to_document(&json!({"_id": {"$oid": "65a000000000000000000000"}}), "filter").unwrap();
        assert!(matches!(d.get("_id"), Some(Bson::ObjectId(_))));
        let d = to_document(&json!({"at": {"$gte": {"$date": "2024-01-01T00:00:00Z"}}}), "filter").unwrap();
        assert!(matches!(
            d.get_document("at").unwrap().get("$gte"),
            Some(Bson::DateTime(_))
        ));
        assert!(to_document(&json!([1]), "filter").is_err());
    }

    #[test]
    fn key_order_preserved() {
        let raw: Value = serde_json::from_str(r#"{"position": 1, "code": -1, "a": 1}"#).unwrap();
        let d = to_document(&raw, "sort").unwrap();
        assert_eq!(d.keys().collect::<Vec<_>>(), ["position", "code", "a"]);
    }

    #[test]
    fn write_stages_rejected_everywhere() {
        let p = policy("");
        for pl in [
            json!([{"$match": {}}, {"$out": "x"}]),
            json!([{"$merge": {"into": "x"}}]),
            json!([{"$facet": {"a": [{"$out": "x"}]}}]),
            json!([{"$lookup": {"from": "b", "pipeline": [{"$merge": "x"}], "as": "b"}}]),
            json!([{"$unionWith": {"coll": "b", "pipeline": [{"$facet": {"z": [{"$out": "q"}]}}]}}]),
        ] {
            let msg = denied(check_pipeline(&p, "app", &pipeline(pl)));
            assert!(msg.contains("read-only"), "{msg}");
        }
    }

    #[test]
    fn unknown_and_admin_stages_rejected() {
        let p = policy("");
        denied(check_pipeline(&p, "app", &pipeline(json!([{"$currentOp": {}}]))));
        denied(check_pipeline(&p, "app", &pipeline(json!([{"$listSessions": {}}]))));
        assert!(check_pipeline(&p, "app", &pipeline(json!([{"$match": {}, "$out": "x"}]))).is_err());
    }

    #[test]
    fn javascript_rejected() {
        let p = policy("");
        denied(check_no_js(&Bson::Document(
            to_document(&json!({"$where": "this.a > 1"}), "f").unwrap(),
        )));
        denied(check_pipeline(
            &p,
            "app",
            &pipeline(json!([{"$project": {"x": {"$function": {"body": "1", "args": [], "lang": "js"}}}}])),
        ));
        denied(check_pipeline(
            &p,
            "app",
            &pipeline(json!([{"$group": {"_id": null, "x": {"$accumulator": {}}}}])),
        ));
        denied(check_no_js(&Bson::Document(
            to_document(&json!({"$and": [{"$expr": {"$function": {}}}]}), "f").unwrap(),
        )));
    }

    #[test]
    fn foreign_collections_checked_against_allowlist() {
        let p = policy(r#"allow = ["app.orders", "app.products"]"#);
        let ok =
            pipeline(json!([{"$lookup": {"from": "products", "localField": "p", "foreignField": "_id", "as": "p"}}]));
        assert_eq!(
            check_pipeline(&p, "app", &ok).unwrap(),
            vec![Ns::new("app", "products")]
        );
        for pl in [
            json!([{"$lookup": {"from": "users", "localField": "u", "foreignField": "_id", "as": "u"}}]),
            json!([{"$unionWith": "users"}]),
            json!([{"$unionWith": {"coll": "users"}}]),
            json!([{"$graphLookup": {"from": "users", "startWith": "$a", "connectFromField": "a", "connectToField": "b", "as": "c"}}]),
            json!([{"$facet": {"x": [{"$lookup": {"from": "users", "pipeline": [], "as": "u"}}]}}]),
            json!([{"$lookup": {"from": {"db": "other", "coll": "orders"}, "pipeline": [], "as": "u"}}]),
        ] {
            denied(check_pipeline(&p, "app", &pipeline(pl)));
        }
    }

    #[test]
    fn masked_references_rejected() {
        let p = policy(r#"mask = ["password"]"#);
        let m = p.masked_fields([&Ns::new("app", "users")]);
        let check = |v: Value| check_masked_refs(&m, &to_bson(&v, "q").unwrap());
        // direct
        denied(check(json!({"password": "x"})));
        denied(check(json!({"auth.password": {"$exists": true}})));
        denied(check(json!({"auth": {"password": "x"}})));
        // via aggregation expressions
        denied(check(json!([{"$project": {"p": "$password"}}])));
        denied(check(json!([{"$group": {"_id": "$auth.password"}}])));
        denied(check(json!([{"$project": {"r": "$$ROOT"}}])));
        denied(check(json!([{"$replaceWith": {"$mergeObjects": ["$$CURRENT", {}]}}])));
        denied(check(json!([{"$project": {"kv": {"$objectToArray": "$auth"}}}])));
        denied(check(json!([{"$project": {"x": {"$getField": "password"}}}])));
        denied(check(
            json!([{"$project": {"x": {"$getField": {"field": {"$concat": ["pass", "word"]}, "input": "$auth"}}}}]),
        ));
        denied(check(
            json!([{"$lookup": {"from": "u", "localField": "password", "foreignField": "x", "as": "y"}}]),
        ));
        denied(check(json!({"$text": {"$search": "hunter2"}})));
        denied(check(json!({"$expr": {"$eq": ["$$u.password", 1]}})));
        denied(check(json!([{"$project": {"p": "$auth.password"}}])));
        denied(check(json!([{"$project": {"p": {"$concat": ["$password", ""]}}}])));
        // allowed
        check(json!([{"$project": {"password": 1, "auth.password": 0, "name": true}}])).unwrap();
        check(json!({"name": "password"})).unwrap();
        check(json!([{"$project": {"name": 1, "x": {"$getField": "name"}}}])).unwrap();
        check(json!({"$expr": {"$eq": ["$$u.name", 1]}})).unwrap();
    }

    #[test]
    fn no_masks_no_restrictions() {
        let p = policy("");
        let m = p.masked_fields([&Ns::new("app", "users")]);
        check_masked_refs(&m, &to_bson(&json!([{"$project": {"r": "$$ROOT"}}]), "q").unwrap()).unwrap();
    }
}
