# proxydb

**Read-only database access for AI agents** (Claude Code and friends) — without giving them credentials.

The agent talks to a small CLI, `proxydb`. Credentials live in a daemon, `proxydbd`, that you start yourself.
The daemon validates every request, executes only read operations, masks sensitive fields and writes an audit log.

```
Claude Code ──► proxydb (CLI, no credentials) ──unix socket──► proxydbd (credentials, validation) ──► MongoDB
```

Supported backends: **MongoDB**. The design is backend-agnostic (Redis etc. are planned as separate crates).

## Features

- **Read-only by construction** — the protocol only has read operations (`find`, `findOne`, `count`, `distinct`,
  `aggregate`, `explain`, listings, stats, schema, dump). There is no `insert`/`update`/`delete`/`drop`/`runCommand`.
- **Pipeline validation** — `$out` and `$merge` are rejected at any nesting level (`$facet`, `$lookup`, `$unionWith`);
  only an allowlist of read stages is accepted.
- **No server-side JavaScript** — `$where`, `$function`, `$accumulator` are rejected anywhere in a query.
- **Hidden credentials** — connection strings are resolved by the daemon from the macOS Keychain, a file,
  an environment variable or a command; they never reach the agent and are redacted from error messages.
- **Multiple connections** with aliases (`--conn dev`, `--conn stage`).
- **Namespace allowlist** — `db.collection` patterns with `*`; also enforced for `$lookup`/`$graphLookup`/`$unionWith`.
  `system.*` collections are hidden unless explicitly allowed.
- **Field masking** — values of configured fields come back as `"***"` at any depth; masked fields cannot be used
  in filters, sorts or expressions, and whole-document tricks (`$$ROOT`, `$objectToArray`, computed `$getField`,
  `$text`) are denied on such connections.
- **Audit log** — every request as a ready-to-paste mongosh command, with status, result count and duration.
- **Schema inference** — field paths, types and presence from a random sample.
- **Dumps for local work** — stream collections into mongodump format and restore them locally with `mongorestore`.
- **Agent-friendly** — compact JSON on stdout, actionable errors on stderr, distinct exit codes, `--help` with
  examples on every command, `proxydb guide`, and a ready-made Claude Code skill.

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
```

Aliases may contain dots — quote them: `[connections."main.dev"]`.

| Key | Default | Meaning |
|---|---|---|
| `socket` | `~/.proxydb/proxydb.sock` | Unix socket (`0600`, directory `0700`) |
| `audit_log` | `~/.proxydb/audit.jsonl` | Audit log path |
| `audit` | `true` | Set `false` to disable the audit log |
| `connections.<alias>.kind` | — | `mongo` |
| `connections.<alias>.uri` | — | Secret reference: `env:`, `file:`, `keychain:SERVICE[#ACCOUNT]`, `cmd:` |
| `connections.<alias>.default` | `false` | Used when `--conn` is omitted (a single connection is the default implicitly) |
| `connections.<alias>.allow` | all | Allowed `db.collection` patterns |
| `connections.<alias>.mask` | none | Field names to mask, globally or per collection pattern |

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

- JSON arguments are strict JSON with MongoDB **Extended JSON** types: `{"$oid": "…"}`, `{"$date": "2024-01-01T00:00:00Z"}`,
  `{"$numberLong": "1"}`, `{"$numberDecimal": "1.5"}`. Any JSON argument can also be `@file.json` or `-` (stdin).
  Key order is preserved.
- Output is compact JSON (relaxed Extended JSON) on stdout; `--pretty` to indent.
- Like mongosh, `find` and `aggregate` return 20 documents by default; a `note:` on stderr tells when more exist
  (`--skip N`, `-l N`, `--all`). No other limits are imposed; `--max-time-ms` is available.

### Exit codes

| Code | Kind | Meaning |
|---|---|---|
| 0 | — | success |
| 2 | `bad_request` | invalid arguments or JSON, unknown connection |
| 3 | `denied` | forbidden by policy (write, JS, allowlist, masked field) |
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

`query` is the command sent to the server in mongosh syntax (`ObjectId(…)`, `ISODate(…)`), pasteable after `use <db>`.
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
- A read-only database user is still recommended as defense in depth.
- Masking is conservative (by field name at any depth). Weak oracles via comparing or sorting whole sub-documents
  that contain masked fields (`{"contact": {"$gt": {…}}}`) are not closed.
- `collation` is not supported yet.

## Architecture

| Crate | Contents |
|---|---|
| [`crates/core`](crates/core) | client ↔ daemon protocol (JSON lines over a unix socket, streaming for dumps), config, secret resolution, audit log, `Connection` trait |
| [`crates/mongo`](crates/mongo) | MongoDB backend: operation types (`proto`), policy (allowlist, masking), validation, execution, schema inference, mongosh rendering |
| [`crates/daemon`](crates/daemon) | `proxydbd` binary |
| [`crates/cli`](crates/cli) | `proxydb` binary, help texts and `proxydb guide` |

Adding a backend: a crate implementing `proxydb_core::Connection` → registration in `connect_all` in the daemon →
a subcommand in the CLI.

## Development

```sh
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
```

Bugs and feature requests go to [issues](https://github.com/n1klion/proxydb/issues); changes land through pull
requests — see [CONTRIBUTING.md](CONTRIBUTING.md).

## License

[MIT](LICENSE)
