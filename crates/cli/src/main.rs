//! proxydb — the untrusted, credential-free half of proxydb, used by AI agents.

use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand, ValueEnum};
use proxydb_core::protocol::{Request, Response};
use proxydb_core::{ErrorKind, ProxyError};
use proxydb_mongo::proto::{
    AggregateArgs, CountArgs, DEFAULT_BATCH, DistinctArgs, ExplainArgs, ExplainTarget, FindArgs, FindOneArgs, MongoOp,
    Verbosity,
};
use serde_json::Value;

mod ch;
mod dump;

const GUIDE: &str = include_str!("guide.md");

const ABOUT: &str = "Read-only database access for AI agents. Credentials stay in the proxydbd daemon; this CLI can only run read queries.";

const MAIN_HELP: &str = "\
Quick start:
  proxydb guide                          Full usage guide (read this first)
  proxydb connections                    List connection aliases
  proxydb mongo dbs                      List databases
  proxydb mongo collections <db>         List collections
  proxydb mongo schema <db> <coll>       Infer fields and types
  proxydb mongo find <db> <coll> -f '{\"status\": \"active\"}' -l 5
  proxydb ch databases                   ClickHouse: list databases (alias: proxydb clickhouse)
  proxydb ch describe <db> <table>       Columns, types, engine, sorting key
  proxydb ch query \"SELECT ...\" -l 5     Read-only SQL

Mongo JSON arguments use MongoDB Extended JSON ({\"$oid\": \"...\"}, {\"$date\": \"...\"}).
Any JSON/SQL argument may be @file or - (stdin).

Exit codes: 0 ok, 2 bad request, 3 denied by policy, 4 database error, 5 daemon/proxy error.";

#[derive(Parser)]
#[command(name = "proxydb", version, about = ABOUT, after_long_help = MAIN_HELP, after_help = "Run `proxydb guide` for the full guide, `proxydb --help` for examples.")]
struct Cli {
    /// Unix socket of proxydbd [default: $PROXYDB_SOCKET or ~/.proxydb/proxydb.sock]
    #[arg(long, global = true, value_name = "PATH")]
    socket: Option<PathBuf>,
    /// Pretty-print JSON output (default: compact)
    #[arg(long, global = true)]
    pretty: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
enum Command {
    /// Print the full usage guide for agents
    Guide,
    /// Check that the daemon is running
    Status,
    /// List configured connection aliases (no credentials)
    Connections,
    /// Read-only MongoDB queries
    #[command(after_long_help = MONGO_HELP)]
    Mongo(MongoCli),
    /// Read-only ClickHouse SQL
    #[command(name = "ch", visible_alias = "clickhouse", after_long_help = ch::HELP)]
    Ch(ch::ChCli),
}

const MONGO_HELP: &str = "\
Examples:
  proxydb mongo dbs
  proxydb mongo --conn stage collections app
  proxydb mongo find app users -f '{\"age\": {\"$gte\": 18}}' -p '{\"name\": 1}' -s '{\"age\": -1}' -l 10
  proxydb mongo aggregate app orders '[{\"$group\": {\"_id\": \"$status\", \"n\": {\"$sum\": 1}}}]'
  proxydb mongo distinct app orders status

Not available (read-only proxy): insert, update, delete, drop, $out, $merge, $where, $function, $accumulator, runCommand.";

#[derive(Args)]
struct MongoCli {
    /// Connection alias (see `proxydb connections`); default connection if omitted
    #[arg(long, global = true, value_name = "ALIAS")]
    conn: Option<String>,
    #[command(subcommand)]
    command: MongoCmd,
}

#[derive(Subcommand)]
enum MongoCmd {
    /// List databases
    Dbs,
    /// List collections of a database
    Collections { db: String },
    /// List indexes of a collection
    Indexes { db: String, coll: String },
    /// Collection size statistics (count, size, index sizes)
    Stats { db: String, coll: String },
    /// Infer field paths, types and presence from a random sample
    #[command(
        after_long_help = "Example:\n  proxydb mongo schema app users --sample 500\n\nOutput: {\"sampled\": N, \"fields\": [{\"path\", \"types\", \"count\", \"presence\", \"masked\"?}]}.\nArray elements appear as `path[]`."
    )]
    Schema {
        db: String,
        coll: String,
        /// Number of documents to sample
        #[arg(long, default_value_t = 100)]
        sample: u32,
    },
    /// Find documents (like db.coll.find())
    #[command(
        after_long_help = "Examples:\n  proxydb mongo find app users -f '{\"email\": {\"$regex\": \"@example.com$\"}}' -p '{\"email\": 1}'\n  proxydb mongo find app orders -f '{\"createdAt\": {\"$gte\": {\"$date\": \"2024-01-01T00:00:00Z\"}}}' -s '{\"createdAt\": -1}' -l 50\n  proxydb mongo find app orders --skip 20          # next page\n\nReturns a JSON array. Default limit is 20 (like mongosh); a note on stderr says when more exist."
    )]
    Find(FindCli),
    /// Find a single document (like db.coll.findOne())
    #[command(
        after_long_help = "Example:\n  proxydb mongo find-one app users -f '{\"_id\": {\"$oid\": \"65a1f0c2e4b0a1b2c3d4e5f6\"}}'\n\nReturns an object or null."
    )]
    FindOne(FindOneCli),
    /// Count documents matching a filter
    #[command(
        after_long_help = "Examples:\n  proxydb mongo count app orders -f '{\"status\": \"paid\"}'\n  proxydb mongo count app orders --estimated     # fast, from metadata, no filter"
    )]
    Count(CountCli),
    /// Distinct values of a field
    #[command(
        after_long_help = "Example:\n  proxydb mongo distinct app orders status -f '{\"amount\": {\"$gt\": 100}}'"
    )]
    Distinct(DistinctCli),
    /// Run an aggregation pipeline (read-only stages only)
    #[command(after_long_help = AGG_HELP)]
    Aggregate(AggregateCli),
    /// Dump collections to disk in mongodump format (restore locally with mongorestore)
    #[command(after_long_help = dump::HELP)]
    Dump(dump::DumpCli),
    /// Show the query plan of a find or aggregate
    #[command(
        after_long_help = "Examples:\n  proxydb mongo explain find app users -f '{\"email\": \"a@b.c\"}'\n  proxydb mongo explain --verbosity execution-stats aggregate app orders '[{\"$match\": {\"status\": \"paid\"}}]'"
    )]
    Explain(ExplainCli),
}

const AGG_HELP: &str = "\
Examples:
  proxydb mongo aggregate app orders '[{\"$match\": {\"status\": \"paid\"}}, {\"$group\": {\"_id\": \"$userId\", \"total\": {\"$sum\": \"$amount\"}}}, {\"$sort\": {\"total\": -1}}]' -l 10
  proxydb mongo aggregate app orders @pipeline.json --all
  cat pipeline.json | proxydb mongo aggregate app orders -

Allowed stages: $addFields $bucket $bucketAuto $collStats $count $densify $facet $fill $geoNear $graphLookup $group
$indexStats $limit $lookup $match $project $redact $replaceRoot $replaceWith $sample $search $searchMeta $set
$setWindowFields $skip $sort $sortByCount $unionWith $unset $unwind $vectorSearch.
Denied: $out, $merge, $where, $function, $accumulator. Collections in $lookup/$unionWith/$graphLookup are checked against the allowlist.";

#[derive(Args)]
struct Ns {
    /// Database name
    db: String,
    /// Collection name
    coll: String,
}

#[derive(Args)]
struct Paging {
    /// Maximum documents to return [default: 20, like mongosh]
    #[arg(short, long, conflicts_with = "all")]
    limit: Option<u64>,
    /// Return all documents (no limit)
    #[arg(long)]
    all: bool,
}

impl Paging {
    fn limit(&self) -> Option<u64> {
        if self.all {
            None
        } else {
            Some(self.limit.unwrap_or(DEFAULT_BATCH))
        }
    }
}

#[derive(Args)]
struct FindCli {
    #[command(flatten)]
    ns: Ns,
    /// Query filter (Extended JSON object)
    #[arg(short, long, value_name = "JSON")]
    filter: Option<String>,
    /// Projection, e.g. '{"name": 1, "_id": 0}'
    #[arg(short, long, value_name = "JSON")]
    projection: Option<String>,
    /// Sort, e.g. '{"createdAt": -1}'
    #[arg(short, long, value_name = "JSON")]
    sort: Option<String>,
    /// Number of documents to skip
    #[arg(long)]
    skip: Option<u64>,
    #[command(flatten)]
    paging: Paging,
    /// Index hint: index name or key pattern JSON
    #[arg(long, value_name = "NAME|JSON")]
    hint: Option<String>,
    /// Server-side time limit in milliseconds
    #[arg(long, value_name = "MS")]
    max_time_ms: Option<u64>,
}

#[derive(Args)]
struct FindOneCli {
    #[command(flatten)]
    ns: Ns,
    #[arg(short, long, value_name = "JSON")]
    filter: Option<String>,
    #[arg(short, long, value_name = "JSON")]
    projection: Option<String>,
    #[arg(short, long, value_name = "JSON")]
    sort: Option<String>,
    #[arg(long)]
    skip: Option<u64>,
    #[arg(long, value_name = "MS")]
    max_time_ms: Option<u64>,
}

#[derive(Args)]
struct CountCli {
    #[command(flatten)]
    ns: Ns,
    #[arg(short, long, value_name = "JSON")]
    filter: Option<String>,
    /// Fast estimate from collection metadata (no filter)
    #[arg(long, conflicts_with = "filter")]
    estimated: bool,
    #[arg(long, value_name = "MS")]
    max_time_ms: Option<u64>,
}

#[derive(Args)]
struct DistinctCli {
    #[command(flatten)]
    ns: Ns,
    /// Field path, e.g. status or address.city
    field: String,
    #[arg(short, long, value_name = "JSON")]
    filter: Option<String>,
    #[arg(long, value_name = "MS")]
    max_time_ms: Option<u64>,
}

#[derive(Args)]
struct AggregateCli {
    #[command(flatten)]
    ns: Ns,
    /// Pipeline: JSON array of stages, @file.json or - for stdin
    pipeline: String,
    #[command(flatten)]
    paging: Paging,
    /// Allow stages to spill to disk
    #[arg(long)]
    allow_disk_use: bool,
    /// Index hint: index name or key pattern JSON
    #[arg(long, value_name = "NAME|JSON")]
    hint: Option<String>,
    #[arg(long, value_name = "MS")]
    max_time_ms: Option<u64>,
}

#[derive(Args)]
struct ExplainCli {
    #[arg(long, value_enum, default_value_t = VerbosityArg::QueryPlanner, global = true)]
    verbosity: VerbosityArg,
    #[command(subcommand)]
    target: ExplainCmd,
}

#[derive(Subcommand)]
enum ExplainCmd {
    /// Explain a find
    Find(FindCli),
    /// Explain an aggregation
    Aggregate(AggregateCli),
}

#[derive(Clone, Copy, ValueEnum)]
enum VerbosityArg {
    QueryPlanner,
    ExecutionStats,
    AllPlansExecution,
}

impl From<VerbosityArg> for Verbosity {
    fn from(v: VerbosityArg) -> Self {
        match v {
            VerbosityArg::QueryPlanner => Verbosity::QueryPlanner,
            VerbosityArg::ExecutionStats => Verbosity::ExecutionStats,
            VerbosityArg::AllPlansExecution => Verbosity::AllPlansExecution,
        }
    }
}

/// Parse a JSON argument: literal JSON, `@file`, or `-` for stdin.
pub(crate) fn json_arg(name: &str, raw: &str) -> Result<Value, ProxyError> {
    let text = if raw == "-" {
        let mut s = String::new();
        std::io::stdin()
            .read_to_string(&mut s)
            .map_err(|e| ProxyError::bad_request(format!("{name}: cannot read stdin: {e}")))?;
        s
    } else if let Some(path) = raw.strip_prefix('@') {
        std::fs::read_to_string(path)
            .map_err(|e| ProxyError::bad_request(format!("{name}: cannot read {path}: {e}")))?
    } else {
        raw.to_string()
    };
    serde_json::from_str(&text).map_err(|e| {
        ProxyError::bad_request(format!(
            "{name}: invalid JSON ({e}). Use strict JSON with quoted keys and Extended JSON types, e.g. {{\"_id\": {{\"$oid\": \"...\"}}}}"
        ))
    })
}

fn opt_json(name: &str, raw: &Option<String>) -> Result<Option<Value>, ProxyError> {
    raw.as_deref().map(|r| json_arg(name, r)).transpose()
}

fn hint_arg(raw: &Option<String>) -> Result<Option<Value>, ProxyError> {
    match raw.as_deref() {
        None => Ok(None),
        Some(r) if r.trim_start().starts_with('{') || r.starts_with('@') => json_arg("--hint", r).map(Some),
        Some(name) => Ok(Some(Value::String(name.to_string()))),
    }
}

impl FindCli {
    fn into_args(self) -> Result<FindArgs, ProxyError> {
        Ok(FindArgs {
            filter: opt_json("--filter", &self.filter)?,
            projection: opt_json("--projection", &self.projection)?,
            sort: opt_json("--sort", &self.sort)?,
            hint: hint_arg(&self.hint)?,
            skip: self.skip,
            limit: self.paging.limit(),
            max_time_ms: self.max_time_ms,
            db: self.ns.db,
            coll: self.ns.coll,
        })
    }
}

impl AggregateCli {
    fn into_args(self) -> Result<AggregateArgs, ProxyError> {
        Ok(AggregateArgs {
            pipeline: json_arg("pipeline", &self.pipeline)?,
            limit: self.paging.limit(),
            allow_disk_use: self.allow_disk_use,
            hint: hint_arg(&self.hint)?,
            max_time_ms: self.max_time_ms,
            db: self.ns.db,
            coll: self.ns.coll,
        })
    }
}

fn mongo_op(cmd: MongoCmd) -> Result<MongoOp, ProxyError> {
    Ok(match cmd {
        MongoCmd::Dbs => MongoOp::ListDatabases,
        MongoCmd::Collections { db } => MongoOp::ListCollections { db },
        MongoCmd::Indexes { db, coll } => MongoOp::ListIndexes { db, coll },
        MongoCmd::Stats { db, coll } => MongoOp::Stats { db, coll },
        MongoCmd::Schema { db, coll, sample } => MongoOp::Schema { db, coll, sample },
        MongoCmd::Find(f) => MongoOp::Find(f.into_args()?),
        MongoCmd::FindOne(f) => MongoOp::FindOne(FindOneArgs {
            filter: opt_json("--filter", &f.filter)?,
            projection: opt_json("--projection", &f.projection)?,
            sort: opt_json("--sort", &f.sort)?,
            skip: f.skip,
            max_time_ms: f.max_time_ms,
            db: f.ns.db,
            coll: f.ns.coll,
        }),
        MongoCmd::Count(c) => MongoOp::Count(CountArgs {
            filter: opt_json("--filter", &c.filter)?,
            estimated: c.estimated,
            max_time_ms: c.max_time_ms,
            db: c.ns.db,
            coll: c.ns.coll,
        }),
        MongoCmd::Distinct(d) => MongoOp::Distinct(DistinctArgs {
            filter: opt_json("--filter", &d.filter)?,
            max_time_ms: d.max_time_ms,
            field: d.field,
            db: d.ns.db,
            coll: d.ns.coll,
        }),
        MongoCmd::Aggregate(a) => MongoOp::Aggregate(a.into_args()?),
        MongoCmd::Dump(_) => return Err(ProxyError::internal("dump is not a single query")),
        MongoCmd::Explain(e) => MongoOp::Explain(ExplainArgs {
            verbosity: e.verbosity.into(),
            target: match e.target {
                // explain shows the plan of the query as written: no implicit batch limit
                ExplainCmd::Find(f) => {
                    let explicit = f.paging.limit;
                    ExplainTarget::Find(FindArgs {
                        limit: explicit,
                        ..f.into_args()?
                    })
                }
                ExplainCmd::Aggregate(a) => {
                    let explicit = a.paging.limit;
                    ExplainTarget::Aggregate(AggregateArgs {
                        limit: explicit,
                        ..a.into_args()?
                    })
                }
            },
        }),
    })
}

fn exit_code(kind: ErrorKind) -> u8 {
    match kind {
        ErrorKind::BadRequest => 2,
        ErrorKind::Denied => 3,
        ErrorKind::Backend => 4,
        ErrorKind::Internal => 5,
    }
}

pub(crate) fn kind_name(kind: ErrorKind) -> &'static str {
    match kind {
        ErrorKind::BadRequest => "bad_request",
        ErrorKind::Denied => "denied",
        ErrorKind::Backend => "backend",
        ErrorKind::Internal => "internal",
    }
}

pub(crate) fn print_json(v: &Value, pretty: bool) {
    let s = if pretty {
        serde_json::to_string_pretty(v)
    } else {
        serde_json::to_string(v)
    };
    println!("{}", s.unwrap_or_else(|_| "null".into()));
}

async fn run(cli: Cli) -> Result<(), ProxyError> {
    let socket = cli
        .socket
        .clone()
        .unwrap_or_else(proxydb_core::config::client_socket_path);
    if let Command::Mongo(m) = &cli.command
        && let MongoCmd::Dump(d) = &m.command
    {
        return dump::run(&socket, m.conn.clone(), d, cli.pretty).await;
    }
    if let Command::Ch(c) = &cli.command {
        let request = Request::Query {
            conn: c.conn.clone(),
            backend: proxydb_clickhouse::KIND.into(),
            op: serde_json::to_value(ch::op(&c.command)?).map_err(|e| ProxyError::internal(e.to_string()))?,
        };
        return match proxydb_core::client::call(&socket, &request).await? {
            Response::Ok { data, notice, .. } => {
                ch::print(&c.command, &data, cli.pretty);
                if let Some(n) = notice {
                    eprintln!("note: {n}");
                }
                Ok(())
            }
            Response::Err { error, .. } => Err(error),
        };
    }
    let request = match cli.command {
        Command::Guide => {
            print!("{GUIDE}");
            return Ok(());
        }
        Command::Status => Request::Ping,
        Command::Connections => Request::Connections,
        Command::Mongo(m) => Request::Query {
            conn: m.conn,
            backend: proxydb_mongo::KIND.into(),
            op: serde_json::to_value(mongo_op(m.command)?).map_err(|e| ProxyError::internal(e.to_string()))?,
        },
        Command::Ch(_) => unreachable!("handled above"),
    };
    match proxydb_core::client::call(&socket, &request).await? {
        Response::Ok { data, notice, .. } => {
            print_json(&data, cli.pretty);
            if let Some(n) = notice {
                eprintln!("note: {n}");
            }
            Ok(())
        }
        Response::Err { error, .. } => Err(error),
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    match rt.block_on(run(cli)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error [{}]: {}", kind_name(e.kind), e.message);
            ExitCode::from(exit_code(e.kind))
        }
    }
}
