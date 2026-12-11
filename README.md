# proxydb

**Read-only database access for AI agents** (Claude Code and friends) — without giving them credentials.

The agent talks to a small CLI, `proxydb`. Credentials live in a daemon, `proxydbd`, that you start yourself.
The daemon validates every request, executes only read operations, masks sensitive fields and writes an audit log.

```
Claude Code ──► proxydb (CLI, no credentials) ──unix socket──► proxydbd (credentials, validation) ──► MongoDB / ClickHouse
```

Supported backends: **MongoDB** and **ClickHouse**. Each backend is a separate crate (Redis etc. are planned).

## Features

### Common

- **Hidden credentials** — connection strings are resolved by the daemon from the macOS Keychain, a file,
  an environment variable or a command; they never reach the agent and are redacted from error messages.
- **Multiple connections** with aliases (`--conn dev`, `--conn stage`).
- **Audit log** — every request in the database's native syntax (mongosh command / SQL), with status, result count
  and duration.
- **Agent-friendly** — compact JSON on stdout, actionable errors on stderr, distinct exit codes, `--help` with
  examples on every command, `proxydb guide`, and a ready-made Claude Code skill.

### MongoDB

- **Read-only by construction** — the protocol only has read operations (`find`, `findOne`, `count`, `distinct`,
  `aggregate`, `explain`, listings, stats, schema, dump). There is no `insert`/`update`/`delete`/`drop`/`runCommand`.
- **Pipeline validation** — `$out` and `$merge` are rejected at any nesting level (`$facet`, `$lookup`, `$unionWith`);
  only an allowlist of read stages is accepted.
- **No server-side JavaScript** — `$where`, `$function`, `$accumulator` are rejected anywhere in a query.
- **Namespace allowlist** — `db.collection` patterns with `*`; also enforced for `$lookup`/`$graphLookup`/`$unionWith`.
  `system.*` collections are hidden unless explicitly allowed.
- **Field masking** — values of configured fields come back as `"***"` at any depth; masked fields cannot be used
  in filters, sorts or expressions, and whole-document tricks (`$$ROOT`, `$objectToArray`, computed `$getField`,
  `$text`) are denied on such connections.
- **Schema inference** — field paths, types and presence from a random sample.
- **Dumps for local work** — stream collections into mongodump format and restore them locally with `mongorestore`.

### ClickHouse

SQL is free-form, so protection is layered — any ClickHouse user is safe through proxydb, even one with write grants:

- **`readonly=1` on every request** — the server itself rejects `INSERT`, `ALTER` (incl. mutations), `DELETE`,
  `UPDATE`, `DROP`, `TRUNCATE`, `CREATE`, `RENAME`, `OPTIMIZE`, `SYSTEM` and setting changes. It is sent last, so
  nothing in the request can lift it. Users whose profile already has `readonly=1`/`2` are detected and handled.
  The daemon verifies that its settings actually take effect: behind a proxy that drops URL settings (e.g. chproxy)
  it sends them in a `SETTINGS` clause instead (and checks in the parse tree that the server read it as settings);
  if neither works, it says so loudly at startup and relies on the validation below.
- **Validation with ClickHouse's own grammar** before anything runs:
  - a port of ClickHouse's SQL lexer (`src/Parsers/Lexer.cpp`) tokenizes the query exactly like the server does
    (strings, `#`/`--`/nested `/* */` comments, `$$heredocs$$`), so nothing can hide from the checks: one statement
    only, `SELECT`/`WITH`/`SHOW`/`DESCRIBE`/`EXISTS`/`EXPLAIN` only, no `INTO OUTFILE`, `FORMAT` or `SETTINGS`;
  - then the server's parser itself: `EXPLAIN AST <query>` (parses, does not execute) — the statement type and every
    function in the tree are checked. `KILL QUERY` (allowed by `readonly=1`!) is denied.
- **No access outside the server** — table and scalar functions that read server files or reach other systems are
  denied (`file`, `url`, `s3`, `remote`, `cluster`, `mysql`, `postgresql`, `executable`, `iceberg*`, …). Table
  functions are allowlisted (`numbers`, `values`, `merge`, `view`, …), so new integrations are blocked by default.
- **Time limit** — `max_execution_time` from the config (`timeout`, default 60 s), per-query `--timeout` up to
  `max_timeout`.
- **20 rows by default** (like the Mongo backend), output as JSON, JSON Lines, CSV, TSV or an aligned table.
  Large integers and Decimals are returned as strings (exact).
- **Query parameters** (`{id:UInt64}` + `-p id=42`) instead of string concatenation.

## Install

Requires Rust (stable, edition 2024).

```sh
git clone https://github.com/n1klion/proxydb.git
cd proxydb
cargo install --path crates/daemon   # proxydbd
cargo install --path crates/cli      # proxydb
```

Both binaries land in `~/.cargo/bin`.

## Setup

### 1. Store the connection string

Recommended on macOS: Keychain, readable only by `proxydbd` (so other processes of your user — including the
agent — cannot read it without a prompt). Leave `-w` last to be prompted for the value:

```sh
security add-generic-password -s proxydb-dev -a proxydb -T ~/.cargo/bin/proxydbd -w
# paste: mongodb://USER:PASSWORD@HOST:27017/?authSource=admin

security add-generic-password -s proxydb-ch-dev -a proxydb -T ~/.cargo/bin/proxydbd -w
# paste: https://USER:PASSWORD@HOST:8443/   (ClickHouse HTTP interface; http://…:8123 without TLS)
```

After reinstalling `proxydbd`, macOS asks once to allow access again.

### 2. Configure

`~/.config/proxydb/config.toml` (or `$PROXYDB_CONFIG`; see [`config.example.toml`](config.example.toml)):

```toml
[connections.dev]
kind = "mongo"
uri = "keychain:proxydb-dev"     # or env:VAR, file:/path, cmd:op read op://vault/item/uri
default = true
allow = ["app.*"]                # optional, default: everything except system.*
mask = ["password", "api_key", { collections = ["app.users"], fields = ["email", "phone"] }]

[connections.stage]
kind = "mongo"
uri = "env:MONGO_STAGE_URI"

[connections.analytics]
kind = "clickhouse"
uri = "keychain:proxydb-ch-dev"  # https://USER:PASSWORD@HOST:8443/[?database=DB]
timeout = 60                     # max_execution_time, seconds (default 60)
max_timeout = 300                # upper bound for `--timeout` (default = timeout)
```

Aliases may contain dots — quote them: `[connections."main.dev"]`.

| Key | Default | Meaning |
|---|---|---|
| `socket` | `~/.proxydb/proxydb.sock` | Unix socket (`0600`, directory `0700`) |
| `audit_log` | `~/.proxydb/audit.jsonl` | Audit log path |
| `audit` | `true` | Set `false` to disable the audit log |
| `connections.<alias>.kind` | — | `mongo` or `clickhouse` |
| `connections.<alias>.uri` | — | Secret reference: `env:`, `file:`, `keychain:SERVICE[#ACCOUNT]`, `cmd:` |
| `connections.<alias>.default` | `false` | Used when `--conn` is omitted (a single connection is the default implicitly) |
| `connections.<alias>.allow` | all | Mongo: allowed `db.collection` patterns |
| `connections.<alias>.mask` | none | Mongo: field names to mask, globally or per collection pattern |
| `connections.<alias>.timeout` | `60` | ClickHouse: default `max_execution_time`, seconds |
| `connections.<alias>.max_timeout` | `timeout` | ClickHouse: largest `--timeout` the agent may request |

ClickHouse URIs: `http(s)://USER:PASSWORD@HOST:PORT/`; the only accepted parameter is `?database=` (default database).
`allow` and `mask` are not supported for ClickHouse yet ([#4](https://github.com/n1klion/proxydb/issues/4),
[#5](https://github.com/n1klion/proxydb/issues/5)) — restrict tables and columns with ClickHouse grants.

Plain connection strings in the config are rejected on purpose.

### 3. Run the daemon

```sh
proxydbd check   # resolves credentials and pings every connection
proxydbd run     # foreground; keep it in a terminal tab or run it via launchd
```

The client finds the daemon at `~/.proxydb/proxydb.sock` (override with `--socket` or `$PROXYDB_SOCKET`).

## Usage

```sh
proxydb status
proxydb connections
proxydb guide                                   # full guide for agents

proxydb mongo dbs
proxydb mongo --conn stage collections app
proxydb mongo schema app users --sample 500
proxydb mongo indexes app users
proxydb mongo stats app orders

proxydb mongo find app users -f '{"age": {"$gte": 18}}' -p '{"name": 1}' -s '{"createdAt": -1}' -l 10
proxydb mongo find-one app users -f '{"_id": {"$oid": "65a1f0c2e4b0a1b2c3d4e5f6"}}'
proxydb mongo count app orders -f '{"status": "paid"}'
proxydb mongo distinct app orders status
proxydb mongo aggregate app orders '[{"$group": {"_id": "$status", "total": {"$sum": "$amount"}}}]'
proxydb mongo explain --verbosity execution-stats find app users -f '{"email": "a@b.c"}'
```

```sh
proxydb ch databases                            # alias: proxydb clickhouse
proxydb ch --conn analytics tables app
proxydb ch describe app events                  # engine, keys, size, columns
proxydb ch query "SELECT event, count() AS n FROM app.events GROUP BY event ORDER BY n DESC" -l 10
proxydb ch query "SELECT * FROM events WHERE user_id = {uid:UInt64}" -d app -p uid=42 --format table
proxydb ch query @report.sql --all --format csv > report.csv
proxydb ch explain "SELECT count() FROM app.events WHERE ts > now() - INTERVAL 1 DAY" --kind estimate
```

MongoDB:

- JSON arguments are strict JSON with MongoDB **Extended JSON** types: `{"$oid": "…"}`, `{"$date": "2024-01-01T00:00:00Z"}`,
  `{"$numberLong": "1"}`, `{"$numberDecimal": "1.5"}`. Any JSON argument can also be `@file.json` or `-` (stdin).
  Key order is preserved.
- Output is compact JSON (relaxed Extended JSON) on stdout; `--pretty` to indent.
- Like mongosh, `find` and `aggregate` return 20 documents by default; a `note:` on stderr tells when more exist
  (`--skip N`, `-l N`, `--all`). No other limits are imposed; `--max-time-ms` is available.

ClickHouse:

- SQL is an argument, `@file.sql` or `-` (stdin); one statement per call (a trailing `;` is fine).
- `query` returns 20 rows by default with a `note:` when more exist (`-l N`, `--all`, or `LIMIT`/`OFFSET` in SQL).
  `--format json|jsonl|csv|tsv|table` (default `json`: array of objects; csv/tsv include a header).
- `-d/--db` sets the default database, `-p name=value` binds `{name:Type}` parameters, `--timeout SECS`.
- Results larger than 256 MiB are refused — aggregate or add `LIMIT`.

### Exit codes

| Code | Kind | Meaning |
|---|---|---|
| 0 | — | success |
| 2 | `bad_request` | invalid arguments or JSON, unknown connection |
| 3 | `denied` | forbidden by policy (write, JS, allowlist, masked field, denied SQL statement or function) |
| 4 | `backend` | the database returned an error |
| 5 | `internal` | daemon not reachable or proxy error |

Errors are printed as `error [kind]: message`.

### Dumps for local development

```sh
proxydb mongo dump app -c products -c orders           # -> ./dump/app/*.bson + *.metadata.json
proxydb mongo dump app --gzip -o /tmp/dev-dump          # all accessible collections
proxydb mongo dump app -c events -f '{"type": "x"}' -l 10000
proxydb mongo dump app -c orders --format json          # JSON Lines (canonical Extended JSON) for mongoimport

mongorestore --uri mongodb://localhost:27017 --nsInclude 'app.*' dump
mongorestore --uri mongodb://localhost:27017 --gzip --nsFrom 'app.*' --nsTo 'app_local.*' /tmp/dev-dump
```

Data is streamed in batches, so large collections do not need to fit in memory. Indexes and collection options are
preserved. Allowlist, masking and the audit log apply; unique indexes on masked fields are made non-unique so the dump
restores. Views are dumped as plain collections. stdout is a JSON summary with counts and the restore command.

## Audit log

`~/.proxydb/audit.jsonl`, one JSON object per request:

```json
{"ts":"2026-01-01T10:00:00.000Z","conn":"dev","backend":"mongo","db":"app","query":"db.orders.find({\"status\": \"paid\"}, {\"_id\": 0, \"amount\": 1}).limit(20)","status":"ok","count":20,"duration_ms":12}
```

```json
{"ts":"2026-01-01T10:00:00.000Z","conn":"analytics","backend":"clickhouse","db":"app","query":"SELECT * FROM events WHERE user_id = {uid:UInt64} /* params: uid=\"42\" */","status":"ok","count":20,"duration_ms":31}
```

`query` is what was sent to the server: a mongosh command (`ObjectId(…)`, `ISODate(…)`, pasteable after `use <db>`)
or the SQL with its parameters.
`status` is `ok`, `denied` or `error`; dumps have `"export": true`. Returned data and credentials are never logged.

```sh
tail -f ~/.proxydb/audit.jsonl
jq -c 'select(.status != "ok")' ~/.proxydb/audit.jsonl
```

## Claude Code integration

1. Install the skill: `mkdir -p ~/.claude/skills && cp -r skills/proxydb ~/.claude/skills/` (invoke with `/proxydb`).
2. Permissions in `.claude/settings.json` (project or `~/.claude/settings.json`):

   ```json
   {
     "permissions": {
       "allow": ["Bash(proxydb:*)"],
       "deny": [
         "Read(~/.config/proxydb/**)",
         "Edit(~/.config/proxydb/**)",
         "Bash(security find-generic-password:*)",
         "Bash(security dump-keychain:*)",
         "Bash(proxydbd:*)"
       ]
     }
   }
   ```

3. Optionally, in `CLAUDE.md`:

   ```markdown
   ## Database access
   Use `proxydb` for all database reads (run `proxydb guide` first). Never look for credentials or connect directly.
   If the daemon is down, ask the user to run `proxydbd run`.
   ```

## Security model and limitations

- Credential hiding targets an agent running as **the same OS user**. `keychain:` with `-T proxydbd` is the strongest
  option; `env:` is weaker (a process environment is visible to the same user); `file:` relies on permission rules.
  For full isolation run `proxydbd` as a different user or on another host and expose only the socket.
- A read-only database user is still recommended as defense in depth (for ClickHouse: `GRANT SELECT` on the needed
  databases only; this is also how to restrict tables and columns today).
- Masking is conservative (by field name at any depth). Weak oracles via comparing or sorting whole sub-documents
  that contain masked fields (`{"contact": {"$gt": {…}}}`) are not closed.
- Mongo: `collation` is not supported yet ([#6](https://github.com/n1klion/proxydb/issues/6)).
- ClickHouse: no table allowlist ([#4](https://github.com/n1klion/proxydb/issues/4)), no column masking
  ([#5](https://github.com/n1klion/proxydb/issues/5)), no dumps ([#3](https://github.com/n1klion/proxydb/issues/3));
  external table functions cannot be enabled yet ([#2](https://github.com/n1klion/proxydb/issues/2)).
- Behind chproxy (or any proxy that drops URL parameters) settings are sent in a `SETTINGS` clause; if the proxy also
  drops `database`, `-d/--db` is refused — qualify table names as `db.table`. `proxydbd check` prints how each
  ClickHouse connection applies its settings.
- ClickHouse users with `readonly=1` in their profile do not allow changing *any* setting, so proxydb cannot set
  `max_execution_time` for them: set it in the user's profile. proxydb still aborts the HTTP request after the timeout.
- Heavy queries are bounded by time (`timeout`), not by memory or rows scanned; use ClickHouse profiles/quotas
  (`max_memory_usage`, `max_rows_to_read`) for those.

## Architecture

| Crate | Contents |
|---|---|
| [`crates/core`](crates/core) | client ↔ daemon protocol (JSON lines over a unix socket, streaming for dumps), config, secret resolution, audit log, `Connection` trait |
| [`crates/mongo`](crates/mongo) | MongoDB backend: operation types (`proto`), policy (allowlist, masking), validation, execution, schema inference, mongosh rendering |
| [`crates/clickhouse`](crates/clickhouse) | ClickHouse backend: operation types (`proto`), port of the ClickHouse lexer, SQL/AST validation, HTTP execution with `readonly=1` |
| [`crates/daemon`](crates/daemon) | `proxydbd` binary |
| [`crates/cli`](crates/cli) | `proxydb` binary, help texts and `proxydb guide` |

Adding a backend: a crate implementing `proxydb_core::Connection` → registration in `connect_all` in the daemon →
a subcommand in the CLI.

## Development

```sh
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features
```

Integration checks run against a throwaway server, e.g. `docker run -d -p 127.0.0.1:18123:8123
-e CLICKHOUSE_PASSWORD=… clickhouse/clickhouse-server` or `mongo:7`.

Bugs and feature requests go to [issues](https://github.com/n1klion/proxydb/issues); changes land through pull
requests — see [CONTRIBUTING.md](CONTRIBUTING.md).

## License

[MIT](LICENSE)
