//! Execution of validated read-only operations against MongoDB.

use std::time::Duration;

use async_trait::async_trait;
use bson::{Bson, Document, doc};
use futures_util::TryStreamExt;
use mongodb::options::Hint;
use mongodb::{Client, Collection, Cursor};
use proxydb_core::{Connection, Output, ProxyError};
use serde_json::Value;

use crate::mask::mask;
use crate::policy::{MaskedFields, MongoSettings, Ns, Policy};
use crate::proto::{
    AggregateArgs, CountArgs, DistinctArgs, ExplainArgs, ExplainTarget, ExportArgs, FindArgs, FindOneArgs, MongoOp,
};
use crate::validate::{self, check_masked_path, check_masked_refs, check_no_js, opt_document};

pub struct MongoConnection {
    client: Client,
    policy: Policy,
    /// Strings that must never appear in error messages (URI, password).
    secrets: Vec<String>,
}

impl MongoConnection {
    pub async fn connect(uri: &str, settings: toml::Table) -> Result<Self, String> {
        let settings: MongoSettings = toml::Value::Table(settings)
            .try_into()
            .map_err(|e| format!("invalid mongo settings: {e}"))?;
        let policy = Policy::from_settings(settings)?;
        let mut secrets = vec![uri.to_string()];
        if let Some(pw) = uri_password(uri) {
            secrets.push(pw);
        }
        let client = Client::with_uri_str(uri)
            .await
            .map_err(|e| redact(&format!("cannot create client: {e}"), &secrets))?;
        Ok(Self {
            client,
            policy,
            secrets,
        })
    }

    /// Round-trip to the server; used by the daemon at startup for diagnostics.
    pub async fn ping(&self) -> Result<(), String> {
        self.client
            .database("admin")
            .run_command(doc! { "ping": 1 })
            .await
            .map(|_| ())
            .map_err(|e| redact(&e.to_string(), &self.secrets))
    }

    fn db_err(&self, e: mongodb::error::Error) -> ProxyError {
        ProxyError::backend(redact(&e.to_string(), &self.secrets))
    }

    fn coll(&self, ns: &Ns) -> Collection<Document> {
        self.client.database(&ns.db).collection(&ns.coll)
    }

    async fn run(&self, op: MongoOp) -> Result<Output, ProxyError> {
        match op {
            MongoOp::ListDatabases => self.list_databases().await,
            MongoOp::ListCollections { db } => self.list_collections(&db).await,
            MongoOp::ListIndexes { db, coll } => self.list_indexes(Ns::new(db, coll)).await,
            MongoOp::Stats { db, coll } => self.stats(Ns::new(db, coll)).await,
            MongoOp::Schema { db, coll, sample } => self.schema(Ns::new(db, coll), sample).await,
            MongoOp::Find(a) => self.find(a).await,
            MongoOp::FindOne(a) => self.find_one(a).await,
            MongoOp::Count(a) => self.count(a).await,
            MongoOp::Distinct(a) => self.distinct(a).await,
            MongoOp::Aggregate(a) => self.aggregate(a).await,
            MongoOp::Explain(a) => self.explain(a).await,
        }
    }

    async fn list_databases(&self) -> Result<Output, ProxyError> {
        let specs = self.client.list_databases().await.map_err(|e| self.db_err(e))?;
        let items: Vec<Value> = specs
            .into_iter()
            .filter(|s| self.policy.db_visible(&s.name))
            .map(|s| serde_json::json!({ "name": s.name, "sizeOnDisk": s.size_on_disk, "empty": s.empty }))
            .collect();
        Ok(list_output(items))
    }

    async fn list_collections(&self, db: &str) -> Result<Output, ProxyError> {
        let mut names = self
            .client
            .database(db)
            .list_collection_names()
            .await
            .map_err(|e| self.db_err(e))?;
        names.retain(|c| self.policy.coll_visible(db, c));
        names.sort();
        Ok(list_output(names.into_iter().map(Value::String).collect()))
    }

    async fn list_indexes(&self, ns: Ns) -> Result<Output, ProxyError> {
        self.policy.check_ns(&ns)?;
        let res = self
            .client
            .database(&ns.db)
            .run_command(doc! { "listIndexes": &ns.coll })
            .await
            .map_err(|e| self.db_err(e))?;
        let batch = res
            .get_document("cursor")
            .and_then(|c| c.get_array("firstBatch"))
            .cloned()
            .unwrap_or_default();
        Ok(list_output(batch.into_iter().map(Bson::into_relaxed_extjson).collect()))
    }

    async fn stats(&self, ns: Ns) -> Result<Output, ProxyError> {
        self.policy.check_ns(&ns)?;
        let cursor = self
            .coll(&ns)
            .aggregate([doc! { "$collStats": { "storageStats": {} } }])
            .await
            .map_err(|e| self.db_err(e))?;
        let docs: Vec<Document> = cursor.try_collect().await.map_err(|e| self.db_err(e))?;
        let summary: Vec<Value> = docs
            .iter()
            .map(|d| {
                let s = d.get_document("storageStats").cloned().unwrap_or_default();
                let mut out = doc! { "ns": ns.to_string() };
                if let Some(shard) = d.get("shard") {
                    out.insert("shard", shard.clone());
                }
                for key in [
                    "count",
                    "size",
                    "avgObjSize",
                    "storageSize",
                    "totalIndexSize",
                    "totalSize",
                    "nindexes",
                    "indexSizes",
                    "capped",
                ] {
                    if let Some(v) = s.get(key) {
                        out.insert(key, v.clone());
                    }
                }
                Bson::Document(out).into_relaxed_extjson()
            })
            .collect();
        Ok(match summary.len() {
            1 => Output {
                data: summary.into_iter().next().unwrap(),
                notice: None,
                count: Some(1),
            },
            _ => list_output(summary),
        })
    }

    async fn schema(&self, ns: Ns, sample: u32) -> Result<Output, ProxyError> {
        self.policy.check_ns(&ns)?;
        if sample == 0 {
            return Err(ProxyError::bad_request("--sample must be greater than 0"));
        }
        let cursor = self
            .coll(&ns)
            .aggregate([doc! { "$sample": { "size": sample as i64 } }])
            .await
            .map_err(|e| self.db_err(e))?;
        let docs: Vec<Document> = cursor.try_collect().await.map_err(|e| self.db_err(e))?;
        let masked = self.policy.masked_fields([&ns]);
        let data = crate::schema::infer(&docs, &masked);
        Ok(Output {
            data,
            notice: None,
            count: Some(docs.len()),
        })
    }

    /// Validate the common parts of a find: namespace, JS, masked references.
    fn prepare_find(&self, a: &FindArgs) -> Result<(Ns, MaskedFields, FindParts), ProxyError> {
        let ns = Ns::new(&a.db, &a.coll);
        self.policy.check_ns(&ns)?;
        let masked = self.policy.masked_fields([&ns]);
        let parts = FindParts {
            filter: opt_document(&a.filter, "filter")?.unwrap_or_default(),
            projection: opt_document(&a.projection, "projection")?,
            sort: opt_document(&a.sort, "sort")?,
            hint: parse_hint(&a.hint)?,
        };
        for d in [Some(&parts.filter), parts.projection.as_ref(), parts.sort.as_ref()]
            .into_iter()
            .flatten()
        {
            check_no_js(&Bson::Document(d.clone()))?;
        }
        check_masked_refs(&masked, &Bson::Document(parts.filter.clone()))?;
        if let Some(p) = &parts.sort {
            check_masked_refs(&masked, &Bson::Document(p.clone()))?;
        }
        if let Some(p) = &parts.projection {
            validate::check_masked_projection(&masked, p)?;
        }
        if let Some(Hint::Keys(k)) = &parts.hint {
            check_masked_refs(&masked, &Bson::Document(k.clone()))?;
        }
        Ok((ns, masked, parts))
    }

    async fn find(&self, a: FindArgs) -> Result<Output, ProxyError> {
        let (ns, masked, p) = self.prepare_find(&a)?;
        let coll = self.coll(&ns);
        let mut q = coll.find(p.filter);
        if let Some(v) = p.projection {
            q = q.projection(v);
        }
        if let Some(v) = p.sort {
            q = q.sort(v);
        }
        if let Some(v) = a.skip {
            q = q.skip(v);
        }
        if let Some(n) = a.limit {
            q = q.limit(i64::try_from(n.saturating_add(1)).unwrap_or(i64::MAX));
        }
        if let Some(h) = p.hint {
            q = q.hint(h);
        }
        if let Some(ms) = a.max_time_ms {
            q = q.max_time(Duration::from_millis(ms));
        }
        let cursor = q.await.map_err(|e| self.db_err(e))?;
        self.collect(cursor, a.limit, a.skip.unwrap_or(0), &masked).await
    }

    async fn find_one(&self, a: FindOneArgs) -> Result<Output, ProxyError> {
        let find = FindArgs {
            db: a.db,
            coll: a.coll,
            filter: a.filter,
            projection: a.projection,
            sort: a.sort,
            skip: a.skip,
            limit: Some(1),
            max_time_ms: a.max_time_ms,
            ..Default::default()
        };
        let out = self.find(find).await?;
        let doc = match out.data {
            Value::Array(mut v) if !v.is_empty() => v.swap_remove(0),
            _ => Value::Null,
        };
        let count = usize::from(!doc.is_null());
        Ok(Output {
            data: doc,
            notice: None,
            count: Some(count),
        })
    }

    async fn count(&self, a: CountArgs) -> Result<Output, ProxyError> {
        let ns = Ns::new(&a.db, &a.coll);
        self.policy.check_ns(&ns)?;
        let coll = self.coll(&ns);
        let n = if a.estimated {
            if a.filter.is_some() {
                return Err(ProxyError::bad_request(
                    "--estimated ignores filters; drop --filter or --estimated",
                ));
            }
            let mut q = coll.estimated_document_count();
            if let Some(ms) = a.max_time_ms {
                q = q.max_time(Duration::from_millis(ms));
            }
            q.await
        } else {
            let filter = opt_document(&a.filter, "filter")?.unwrap_or_default();
            let b = Bson::Document(filter.clone());
            check_no_js(&b)?;
            check_masked_refs(&self.policy.masked_fields([&ns]), &b)?;
            let mut q = coll.count_documents(filter);
            if let Some(ms) = a.max_time_ms {
                q = q.max_time(Duration::from_millis(ms));
            }
            q.await
        }
        .map_err(|e| self.db_err(e))?;
        Ok(Output {
            data: Value::from(n),
            notice: None,
            count: Some(1),
        })
    }

    async fn distinct(&self, a: DistinctArgs) -> Result<Output, ProxyError> {
        let ns = Ns::new(&a.db, &a.coll);
        self.policy.check_ns(&ns)?;
        let masked = self.policy.masked_fields([&ns]);
        check_masked_path(&masked, &a.field)?;
        let filter = opt_document(&a.filter, "filter")?.unwrap_or_default();
        let b = Bson::Document(filter.clone());
        check_no_js(&b)?;
        check_masked_refs(&masked, &b)?;
        let coll = self.coll(&ns);
        let mut q = coll.distinct(&a.field, filter);
        if let Some(ms) = a.max_time_ms {
            q = q.max_time(Duration::from_millis(ms));
        }
        let values = q.await.map_err(|e| self.db_err(e))?;
        let items = values
            .into_iter()
            .map(|mut v| {
                mask(&mut v, &masked);
                v.into_relaxed_extjson()
            })
            .collect();
        Ok(list_output(items))
    }

    fn prepare_aggregate(&self, a: &AggregateArgs) -> Result<(Ns, MaskedFields, Vec<Document>), ProxyError> {
        let ns = Ns::new(&a.db, &a.coll);
        self.policy.check_ns(&ns)?;
        let pipeline = validate::to_pipeline(&a.pipeline)?;
        let mut touched = validate::check_pipeline(&self.policy, &a.db, &pipeline)?;
        touched.push(ns.clone());
        let masked = self.policy.masked_fields(&touched);
        check_masked_refs(
            &masked,
            &Bson::Array(pipeline.iter().cloned().map(Bson::Document).collect()),
        )?;
        Ok((ns, masked, pipeline))
    }

    async fn aggregate(&self, a: AggregateArgs) -> Result<Output, ProxyError> {
        let (ns, masked, pipeline) = self.prepare_aggregate(&a)?;
        let coll = self.coll(&ns);
        let mut q = coll.aggregate(pipeline);
        if a.allow_disk_use {
            q = q.allow_disk_use(true);
        }
        if let Some(h) = parse_hint(&a.hint)? {
            q = q.hint(h);
        }
        if let Some(ms) = a.max_time_ms {
            q = q.max_time(Duration::from_millis(ms));
        }
        let cursor = q.await.map_err(|e| self.db_err(e))?;
        self.collect(cursor, a.limit, 0, &masked).await
    }

    async fn explain(&self, a: ExplainArgs) -> Result<Output, ProxyError> {
        let (db, inner) = match &a.target {
            ExplainTarget::Find(f) => {
                let (_, _, p) = self.prepare_find(f)?;
                let mut cmd = doc! { "find": &f.coll, "filter": p.filter };
                if let Some(v) = p.projection {
                    cmd.insert("projection", v);
                }
                if let Some(v) = p.sort {
                    cmd.insert("sort", v);
                }
                if let Some(v) = f.skip {
                    cmd.insert("skip", v as i64);
                }
                if let Some(v) = f.limit {
                    cmd.insert("limit", v as i64);
                }
                if let Some(h) = &f.hint {
                    cmd.insert(
                        "hint",
                        Bson::try_from(h.clone()).map_err(|e| ProxyError::bad_request(e.to_string()))?,
                    );
                }
                if let Some(ms) = f.max_time_ms {
                    cmd.insert("maxTimeMS", ms as i64);
                }
                (&f.db, cmd)
            }
            ExplainTarget::Aggregate(g) => {
                let (_, _, pipeline) = self.prepare_aggregate(g)?;
                let mut cmd = doc! { "aggregate": &g.coll, "pipeline": pipeline, "cursor": {} };
                if g.allow_disk_use {
                    cmd.insert("allowDiskUse", true);
                }
                if let Some(h) = &g.hint {
                    cmd.insert(
                        "hint",
                        Bson::try_from(h.clone()).map_err(|e| ProxyError::bad_request(e.to_string()))?,
                    );
                }
                if let Some(ms) = g.max_time_ms {
                    cmd.insert("maxTimeMS", ms as i64);
                }
                (&g.db, cmd)
            }
        };
        let res = self
            .client
            .database(db)
            .run_command(doc! { "explain": inner, "verbosity": a.verbosity.as_str() })
            .await
            .map_err(|e| self.db_err(e))?;
        Ok(Output {
            data: Bson::Document(res).into_relaxed_extjson(),
            notice: None,
            count: Some(1),
        })
    }

    async fn export_collection(
        &self,
        a: ExportArgs,
        tx: tokio::sync::mpsc::Sender<Vec<Value>>,
    ) -> Result<Output, ProxyError> {
        const BATCH_DOCS: usize = 1000;
        const BATCH_BYTES: usize = 8 * 1024 * 1024;

        let ns = Ns::new(&a.db, &a.coll);
        self.policy.check_ns(&ns)?;
        let masked = self.policy.masked_fields([&ns]);
        let filter = opt_document(&a.filter, "filter")?.unwrap_or_default();
        let b = Bson::Document(filter.clone());
        check_no_js(&b)?;
        check_masked_refs(&masked, &b)?;

        // Metadata first so a failure here does not leave a half-written dump.
        let (options, kind) = self.collection_options(&ns).await?;
        let (indexes, relaxed) = self.export_indexes(&ns, &masked).await?;

        let coll = self.coll(&ns);
        let mut q = coll.find(filter).batch_size(BATCH_DOCS as u32);
        if let Some(n) = a.limit {
            q = q.limit(i64::try_from(n).unwrap_or(i64::MAX));
        }
        let mut cursor = q.await.map_err(|e| self.db_err(e))?;
        let (mut batch, mut bytes, mut total) = (Vec::with_capacity(BATCH_DOCS), 0usize, 0usize);
        let closed = || ProxyError::internal("client disconnected during dump");
        while cursor.advance().await.map_err(|e| self.db_err(e))? {
            bytes += cursor.current().as_bytes().len();
            let mut doc = Bson::Document(cursor.deserialize_current().map_err(|e| self.db_err(e))?);
            mask(&mut doc, &masked);
            batch.push(doc.into_canonical_extjson());
            total += 1;
            if batch.len() >= BATCH_DOCS || bytes >= BATCH_BYTES {
                tx.send(std::mem::take(&mut batch)).await.map_err(|_| closed())?;
                bytes = 0;
            }
        }
        if !batch.is_empty() {
            tx.send(batch).await.map_err(|_| closed())?;
        }

        let mut notes = Vec::new();
        if kind == "view" {
            notes.push(format!(
                "{ns} is a view; its documents were dumped as a regular collection"
            ));
        }
        if !masked.is_empty() {
            let names: Vec<&str> = masked.names().collect();
            notes.push(format!(
                "masked fields are dumped as \"***\" if present: {}",
                names.join(", ")
            ));
        }
        if !relaxed.is_empty() {
            notes.push(format!(
                "unique flag removed from indexes on masked fields so the dump restores: {}",
                relaxed.join(", ")
            ));
        }
        Ok(Output {
            data: serde_json::json!({ "count": total, "options": options, "indexes": indexes }),
            notice: (!notes.is_empty()).then(|| notes.join("; ")),
            count: Some(total),
        })
    }

    /// Collection options (canonical Extended JSON) and type, as mongodump writes them.
    async fn collection_options(&self, ns: &Ns) -> Result<(Value, String), ProxyError> {
        let res = self
            .client
            .database(&ns.db)
            .run_command(doc! { "listCollections": 1, "filter": { "name": &ns.coll } })
            .await
            .map_err(|e| self.db_err(e))?;
        let info = res
            .get_document("cursor")
            .and_then(|c| c.get_array("firstBatch"))
            .ok()
            .and_then(|b| b.first())
            .and_then(Bson::as_document)
            .ok_or_else(|| ProxyError::bad_request(format!("collection {ns} does not exist")))?;
        let kind = info.get_str("type").unwrap_or("collection").to_string();
        let options = match kind.as_str() {
            // A view is restored as a plain collection: drop viewOn/pipeline.
            "view" => doc! {},
            _ => info.get_document("options").cloned().unwrap_or_default(),
        };
        Ok((Bson::Document(options).into_canonical_extjson(), kind))
    }

    /// Index specs for the dump, plus names of unique indexes made non-unique because they cover masked fields.
    async fn export_indexes(&self, ns: &Ns, masked: &MaskedFields) -> Result<(Vec<Value>, Vec<String>), ProxyError> {
        let res = self
            .client
            .database(&ns.db)
            .run_command(doc! { "listIndexes": &ns.coll })
            .await;
        let res = match res {
            Ok(r) => r,
            // Views have no indexes.
            Err(e) if e.to_string().contains("is a view") => return Ok((Vec::new(), Vec::new())),
            Err(e) => return Err(self.db_err(e)),
        };
        let batch = res
            .get_document("cursor")
            .and_then(|c| c.get_array("firstBatch"))
            .cloned()
            .unwrap_or_default();
        let mut relaxed = Vec::new();
        let indexes = batch
            .into_iter()
            .map(|mut b| {
                if let Bson::Document(idx) = &mut b {
                    let on_masked = idx
                        .get_document("key")
                        .map(|k| k.keys().any(|f| masked.touches_path(f).is_some()))
                        .unwrap_or(false);
                    if on_masked && idx.remove("unique").is_some() {
                        relaxed.push(idx.get_str("name").unwrap_or("?").to_string());
                    }
                }
                b.into_canonical_extjson()
            })
            .collect();
        Ok((indexes, relaxed))
    }

    /// Drain a cursor up to `limit` documents (one extra is fetched to detect more data).
    async fn collect(
        &self,
        mut cursor: Cursor<Document>,
        limit: Option<u64>,
        skip: u64,
        masked: &MaskedFields,
    ) -> Result<Output, ProxyError> {
        let mut items = Vec::new();
        let mut more = false;
        while let Some(d) = cursor.try_next().await.map_err(|e| self.db_err(e))? {
            if limit.is_some_and(|n| items.len() as u64 >= n) {
                more = true;
                break;
            }
            let mut b = Bson::Document(d);
            mask(&mut b, masked);
            items.push(b.into_relaxed_extjson());
        }
        let n = items.len() as u64;
        let notice = more.then(|| {
            format!(
                "returned {n} document(s); more are available: use --skip {} for the next page, a larger --limit, or --all",
                skip + n
            )
        });
        Ok(Output {
            count: Some(items.len()),
            data: Value::Array(items),
            notice,
        })
    }
}

struct FindParts {
    filter: Document,
    projection: Option<Document>,
    sort: Option<Document>,
    hint: Option<Hint>,
}

fn list_output(items: Vec<Value>) -> Output {
    Output {
        count: Some(items.len()),
        data: Value::Array(items),
        notice: None,
    }
}

fn parse_hint(v: &Option<Value>) -> Result<Option<Hint>, ProxyError> {
    match v {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(Hint::Name(s.clone()))),
        Some(other) => Ok(Some(Hint::Keys(validate::to_document(other, "hint")?))),
    }
}

fn uri_password(uri: &str) -> Option<String> {
    let rest = uri.split_once("://")?.1;
    let userinfo = rest.split_once('@')?.0;
    let pw = userinfo.split_once(':')?.1;
    (!pw.is_empty()).then(|| pw.to_string())
}

fn redact(msg: &str, secrets: &[String]) -> String {
    secrets
        .iter()
        .fold(msg.to_string(), |m, s| m.replace(s.as_str(), "<redacted>"))
}

#[async_trait]
impl Connection for MongoConnection {
    fn kind(&self) -> &'static str {
        crate::KIND
    }

    fn describe(&self, op: &Value) -> Option<proxydb_core::QueryDescription> {
        let (db, query) = match serde_json::from_value::<MongoOp>(op.clone()) {
            Ok(op) => crate::shell::render(&op),
            Err(_) => crate::shell::render_export(&serde_json::from_value::<ExportArgs>(op.clone()).ok()?),
        };
        Some(proxydb_core::QueryDescription { db, query })
    }

    async fn export(&self, op: Value, tx: tokio::sync::mpsc::Sender<Vec<Value>>) -> Result<Output, ProxyError> {
        let args: ExportArgs =
            serde_json::from_value(op).map_err(|e| ProxyError::bad_request(format!("malformed dump request: {e}")))?;
        self.export_collection(args, tx).await
    }

    async fn health(&self) -> Result<(), ProxyError> {
        self.ping().await.map_err(ProxyError::backend)
    }

    async fn execute(&self, op: Value) -> Result<Output, ProxyError> {
        let op: MongoOp = serde_json::from_value(op)
            .map_err(|e| ProxyError::bad_request(format!("unsupported or malformed mongo operation: {e}")))?;
        self.run(op).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_extraction_and_redaction() {
        let uri = "mongodb://reader:s3cr%40t@db.example:27017/?authSource=admin";
        let pw = uri_password(uri).unwrap();
        assert_eq!(pw, "s3cr%40t");
        let msg = format!("failed for {uri} with {pw}");
        let red = redact(&msg, &[uri.to_string(), pw]);
        assert!(!red.contains("s3cr"));
        assert_eq!(uri_password("mongodb://host"), None);
    }
}
