//! `proxydb mongo dump`: stream collections from the daemon into mongodump-format files
//! (`<out>/<db>/<coll>.bson` + `<coll>.metadata.json`, optionally gzipped) or JSON Lines.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use clap::{Args, ValueEnum};
use flate2::Compression;
use flate2::write::GzEncoder;
use proxydb_core::ProxyError;
use proxydb_core::client::{call, call_stream};
use proxydb_core::protocol::{Request, Response};
use proxydb_mongo::proto::{ExportArgs, MongoOp};
use serde_json::{Value, json};

pub const HELP: &str = "\
Examples:
  proxydb mongo dump app -c products -c orders            # -> ./dump/app/*.bson
  proxydb mongo dump app --gzip -o /tmp/dev-dump                    # all accessible collections
  proxydb mongo dump app -c events -f '{\"createdAt\": {\"$gte\": {\"$date\": \"2024-06-01T00:00:00Z\"}}}' -l 10000
  proxydb mongo dump app -c orders --format json                    # JSON Lines (canonical Extended JSON)

Restore locally (writes only to the database you point it at):
  mongorestore --uri mongodb://localhost:27017 --nsInclude 'app.*' dump/
  mongorestore --uri mongodb://localhost:27017 --gzip --nsFrom 'app.*' --nsTo 'app_local.*' /tmp/dev-dump

Allowlist, masking (values become \"***\") and the audit log apply to dumps.
Without -c, every accessible collection of the database is dumped (system.* excluded); check sizes
first with `proxydb mongo stats <db> <coll>`.";

#[derive(Args)]
pub struct DumpCli {
    /// Database name
    db: String,
    /// Collection to dump (repeatable) [default: all accessible collections]
    #[arg(short = 'c', long = "coll", value_name = "COLL")]
    colls: Vec<String>,
    /// Output directory (files go to <OUT>/<db>/)
    #[arg(short, long, default_value = "dump", value_name = "DIR")]
    out: PathBuf,
    /// Only documents matching this filter (applied to every collection)
    #[arg(short, long, value_name = "JSON")]
    filter: Option<String>,
    /// Maximum documents per collection
    #[arg(short, long)]
    limit: Option<u64>,
    /// Gzip output files (use `mongorestore --gzip`)
    #[arg(long)]
    gzip: bool,
    /// Output format
    #[arg(long, value_enum, default_value_t = DumpFormat::Bson)]
    format: DumpFormat,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum DumpFormat {
    /// mongodump layout: .bson + .metadata.json (indexes, options) for mongorestore
    Bson,
    /// JSON Lines of canonical Extended JSON, for mongoimport
    Json,
}

enum Sink {
    Plain(BufWriter<File>),
    Gz(GzEncoder<BufWriter<File>>),
}

impl Sink {
    fn create(path: &Path, gzip: bool) -> std::io::Result<Self> {
        let w = BufWriter::with_capacity(1 << 20, File::create(path)?);
        Ok(if gzip {
            Sink::Gz(GzEncoder::new(w, Compression::default()))
        } else {
            Sink::Plain(w)
        })
    }
    fn finish(self) -> std::io::Result<()> {
        match self {
            Sink::Plain(mut w) => w.flush(),
            Sink::Gz(g) => g.finish()?.flush(),
        }
    }
}

impl Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Sink::Plain(w) => w.write(buf),
            Sink::Gz(w) => w.write(buf),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Sink::Plain(w) => w.flush(),
            Sink::Gz(w) => w.flush(),
        }
    }
}

fn io_err(path: &Path, e: impl std::fmt::Display) -> ProxyError {
    ProxyError::internal(format!("{}: {e}", path.display()))
}

pub async fn run(socket: &Path, conn: Option<String>, a: &DumpCli, pretty: bool) -> Result<(), ProxyError> {
    let filter = a
        .filter
        .as_deref()
        .map(|f| crate::json_arg("--filter", f))
        .transpose()?;

    let colls = if a.colls.is_empty() {
        let req = Request::Query {
            conn: conn.clone(),
            backend: proxydb_mongo::KIND.into(),
            op: serde_json::to_value(MongoOp::ListCollections { db: a.db.clone() }).expect("serializable"),
        };
        match call(socket, &req).await? {
            Response::Ok { data, .. } => serde_json::from_value::<Vec<String>>(data)
                .map_err(|e| ProxyError::internal(format!("bad collection list: {e}")))?
                .into_iter()
                .filter(|c| !c.starts_with("system."))
                .collect(),
            Response::Err { error, .. } => return Err(error),
        }
    } else {
        a.colls.clone()
    };
    if colls.is_empty() {
        return Err(ProxyError::bad_request(format!(
            "no accessible collections in {}",
            a.db
        )));
    }

    let dir = a.out.join(&a.db);
    std::fs::create_dir_all(&dir).map_err(|e| io_err(&dir, e))?;
    let gz = if a.gzip { ".gz" } else { "" };

    let mut done = Vec::new();
    let mut failed = Vec::new();
    let mut last_err: Option<ProxyError> = None;

    for coll in &colls {
        let ext = if a.format == DumpFormat::Bson { "bson" } else { "json" };
        let path = dir.join(format!("{coll}.{ext}{gz}"));
        match dump_one(socket, &conn, a, coll, filter.clone(), &path).await {
            Ok((count, notice)) => {
                eprintln!("dumped {}.{coll}: {count} document(s) -> {}", a.db, path.display());
                if let Some(n) = notice {
                    eprintln!("note: {n}");
                }
                done.push(json!({ "collection": coll, "count": count, "file": path }));
            }
            Err(e) => {
                let _ = std::fs::remove_file(&path);
                eprintln!("error [{}]: {}.{coll}: {}", crate::kind_name(e.kind), a.db, e.message);
                failed.push(json!({ "collection": coll, "error": e.message }));
                last_err = Some(e);
            }
        }
    }

    let restore = match a.format {
        DumpFormat::Bson => format!(
            "mongorestore --uri mongodb://localhost:27017{} --nsInclude '{}.*' {}",
            if a.gzip { " --gzip" } else { "" },
            a.db,
            a.out.display()
        ),
        DumpFormat::Json if a.gzip => format!(
            "gunzip -c {}/<coll>.json.gz | mongoimport --uri mongodb://localhost:27017 --db {} --collection <coll>",
            dir.display(),
            a.db
        ),
        DumpFormat::Json => format!(
            "mongoimport --uri mongodb://localhost:27017 --db {} --collection <coll> --file {}/<coll>.json",
            a.db,
            dir.display()
        ),
    };
    let mut summary = json!({ "dir": dir, "collections": done, "restore": restore });
    if !failed.is_empty() {
        summary["failed"] = Value::Array(failed);
    }
    crate::print_json(&summary, pretty);
    match last_err {
        Some(e) => Err(ProxyError::new(e.kind, "some collections were not dumped (see above)")),
        None => Ok(()),
    }
}

async fn dump_one(
    socket: &Path,
    conn: &Option<String>,
    a: &DumpCli,
    coll: &str,
    filter: Option<Value>,
    path: &Path,
) -> Result<(usize, Option<String>), ProxyError> {
    let req = Request::Export {
        conn: conn.clone(),
        backend: proxydb_mongo::KIND.into(),
        op: serde_json::to_value(ExportArgs {
            db: a.db.clone(),
            coll: coll.into(),
            filter,
            limit: a.limit,
        })
        .expect("serializable"),
    };
    let mut sink = Some(Sink::create(path, a.gzip).map_err(|e| io_err(path, e))?);
    let mut count = 0usize;
    let mut next_report = 100_000usize;
    let format = a.format;
    let response = call_stream(socket, &req, |docs| {
        let w = sink.as_mut().expect("open until finished");
        for v in docs {
            match format {
                DumpFormat::Bson => {
                    let doc = match bson::Bson::try_from(v) {
                        Ok(bson::Bson::Document(d)) => d,
                        _ => return Err(ProxyError::internal("daemon sent a non-document record")),
                    };
                    doc.to_writer(&mut *w).map_err(|e| io_err(path, e))?;
                }
                DumpFormat::Json => {
                    serde_json::to_writer(&mut *w, &v).map_err(|e| io_err(path, e))?;
                    w.write_all(b"\n").map_err(|e| io_err(path, e))?;
                }
            }
            count += 1;
        }
        if count >= next_report {
            eprintln!("  {}.{coll}: {count} documents...", a.db);
            next_report += 100_000;
        }
        Ok(())
    })
    .await?;
    sink.take().expect("open").finish().map_err(|e| io_err(path, e))?;

    let (data, notice) = match response {
        Response::Ok { data, notice, .. } => (data, notice),
        Response::Err { error, .. } => return Err(error),
    };
    if a.format == DumpFormat::Bson {
        let gz = if a.gzip { ".gz" } else { "" };
        let meta_path = path.with_file_name(format!("{coll}.metadata.json{gz}"));
        let meta = json!({
            "options": data.get("options").cloned().unwrap_or_else(|| json!({})),
            "indexes": data.get("indexes").cloned().unwrap_or_else(|| json!([])),
            "collectionName": coll,
            "type": "collection",
        });
        let mut w = Sink::create(&meta_path, a.gzip).map_err(|e| io_err(&meta_path, e))?;
        serde_json::to_writer(&mut w, &meta).map_err(|e| io_err(&meta_path, e))?;
        w.finish().map_err(|e| io_err(&meta_path, e))?;
    }
    Ok((count, notice))
}
