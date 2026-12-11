---
name: proxydb
description: "Read-only access to the user's databases (MongoDB and ClickHouse) through the `proxydb` CLI — MongoDB: list dbs/collections, schema, find, count, distinct, aggregate, explain, dumps for a local restore; ClickHouse: databases, tables, describe, read-only SQL queries, explain. Use whenever the user asks about data in a database (e.g. \"what's in the orders collection on dev\", \"how many events yesterday in clickhouse\", \"pull dev data locally\")."
trigger: /proxydb
---

# /proxydb

`proxydb` is a read-only CLI to the user's databases. Credentials live in the `proxydbd` daemon that
the user runs; you never see them. Every request is written to an audit log the user reads.

## Rules

- Use `proxydb` for every database read. Never look for credentials (config, Keychain, env, `ps`),
  never run `proxydbd`, never connect with `mongosh`/`clickhouse-client`/drivers/HTTP directly.
- Writes are impossible by design. If the user asks for a change, show the query they could run
  themselves instead of trying to work around the proxy.
- `error [denied]` (exit 3) is policy: do not retry variations to get around it; tell the user what
  was denied (they can change `allow`/`mask` in their config).
- `error [internal]: cannot connect to proxydbd` (exit 5): ask the user to start `proxydbd run`.
- Do not request secret-looking fields (`api_key`, `*_secret`, `password`, `token`, private keys)
  unless the user explicitly asks for them; use projections.

## Workflow

1. Orient: `proxydb connections` (shows each alias's kind) → `proxydb mongo dbs` → `proxydb mongo collections <db>`
   (ClickHouse: `proxydb ch databases` → `tables <db>` → `describe <db> <table>`).
   Collection names may differ from what the user says (`order` vs `orders`):
   list and match, then say which one you used.
2. Learn the shape before querying: `proxydb mongo schema <db> <coll> --sample 200` / `proxydb ch describe`
   (pipe to `jq -c '.fields[] | {path, types, presence}'` for big schemas).
3. Query narrowly: projections, filters, `count`, `distinct`, `$group` — not whole collections.
4. Answer with a table/summary; mention the connection, db and collection you used.

`proxydb connections` lists the aliases; pick the one the user means (e.g. `dev`, `stage`).

## Commands (ClickHouse)

```sh
proxydb ch [--conn ALIAS] databases                       # alias: proxydb clickhouse
proxydb ch tables <db>
proxydb ch describe <db> <table>                          # engine, sorting/partition key, rows, columns
proxydb ch query "<SQL>" [-d DB] [-p NAME=VALUE]... [-l N | --all] [--format json|jsonl|csv|tsv|table] [--timeout SECS]
proxydb ch explain "<SELECT>" [--kind plan|pipeline|syntax|ast|estimate|query-tree] [-d DB] [-p NAME=VALUE]...
```

- One read-only statement per call: `SELECT`/`WITH`, `SHOW`, `DESCRIBE`, `EXISTS`, `EXPLAIN`. SQL may be `@file.sql` or `-`.
- Bind values with `{name:Type}` + `-p name=value`; don't paste user values into SQL.
- Tables can be huge: `describe` first (total_rows, sorting key), filter on the sorting/partition key,
  aggregate in SQL, `explain --kind estimate` before big scans. Queries have a time limit (`--timeout` up to the
  configured max); on `TIMEOUT_EXCEEDED` narrow the query instead of raising the timeout blindly.
- 20 rows by default (`note:` on stderr when more exist) → `-l N`, `--all`, or `LIMIT`/`OFFSET`.
- Denied: writes/DDL, `SYSTEM`, `KILL`, `SET`, `INTO OUTFILE`, `FORMAT`/`SETTINGS` clauses (use `--format`/`--timeout`),
  functions reaching outside the server (`file`, `url`, `s3`, `remote`, `cluster`, `mysql`, …).

```sh
proxydb ch query "SELECT toDate(ts) AS d, count() AS n FROM app.events WHERE ts >= today() - 7 GROUP BY d ORDER BY d" --format table
proxydb ch query "SELECT * FROM app.events WHERE user_id = {uid:UInt64} ORDER BY ts DESC" -p uid=42 -l 5
```

## Commands (MongoDB)

```sh
proxydb mongo [--conn ALIAS] dbs
proxydb mongo collections <db>
proxydb mongo indexes <db> <coll>
proxydb mongo stats <db> <coll>
proxydb mongo schema <db> <coll> [--sample N]
proxydb mongo find <db> <coll> [-f FILTER] [-p PROJECTION] [-s SORT] [--skip N] [-l N | --all] [--hint H] [--max-time-ms MS]
proxydb mongo find-one <db> <coll> [-f FILTER] [-p PROJECTION] [-s SORT] [--skip N]
proxydb mongo count <db> <coll> [-f FILTER | --estimated]
proxydb mongo distinct <db> <coll> <field> [-f FILTER]
proxydb mongo aggregate <db> <coll> <PIPELINE> [-l N | --all] [--allow-disk-use]
proxydb mongo explain [--verbosity query-planner|execution-stats|all-plans-execution] find|aggregate ...
proxydb mongo dump <db> [-c COLL]... [-o DIR=dump] [-f FILTER] [-l N] [--gzip] [--format bson|json]
```

`proxydb guide` prints the full guide; every subcommand has `--help` with examples.

### JSON arguments

Strict JSON in single quotes, MongoDB **Extended JSON** for types. `@file.json` or `-` (stdin) also work.

| Type | Write as |
|---|---|
| ObjectId | `{"$oid": "65a1f0c2e4b0a1b2c3d4e5f6"}` |
| Date | `{"$date": "2024-05-01T00:00:00Z"}` |
| Long / Decimal | `{"$numberLong": "123"}` / `{"$numberDecimal": "1.5"}` |
| Regex | `{"$regex": "^usd", "$options": "i"}` |

Key order is preserved (matters for multi-key sorts).

```sh
proxydb mongo find app products -f '{"code": {"$in": ["usdt", "usdc"]}}' -p '{"_id": 0, "code": 1, "network": 1}' -s '{"position": 1}'
proxydb mongo aggregate app orders '[{"$match": {"status": "paid"}}, {"$group": {"_id": "$userId", "total": {"$sum": "$amount"}}}, {"$sort": {"total": -1}}]' -l 10
```

## Dump → local restore

For "pull dev data locally / run locally with real data":

1. Check sizes: `proxydb mongo stats <db> <coll>` (or `dbs` for totals). Prefer `-c` for the
   collections actually needed and `-f`/`-l` for big ones; ask the user before dumping many GB.
2. Dump: `proxydb mongo dump app -c products -c orders -o ./dump` (add `--gzip` for big data).
   Files: `<dir>/<db>/<coll>.bson` + `.metadata.json` (indexes, options) — mongodump layout.
3. Restore into the LOCAL database only (localhost / docker), using the `restore` command printed
   in the summary, e.g. `mongorestore --uri mongodb://localhost:27017 --nsInclude 'app.*' ./dump`
   (`--drop` to replace existing local collections, `--nsFrom/--nsTo` to rename the db).
   Never point mongorestore at a remote/dev/prod URI.

Masked fields arrive as `"***"` (unique indexes on them become non-unique), views become plain
collections. The summary JSON lists per-collection counts and failures (exit code ≠ 0 if any failed).

## Output

- stdout: compact JSON (`--pretty` to indent). find/aggregate/distinct/lists → array; find-one → object|null; count → number.
- `find`/`aggregate` return 20 documents by default (like mongosh). A `note:` on stderr says when more
  exist → `--skip N` for the next page, `-l N`, or `--all`.
- Use `jq` to shape results for the user, e.g. `| jq -r '.[] | [.code, .network] | @tsv' | column -t`.

## Policy you may hit (MongoDB)

- Allowlist: only listed namespaces are visible; `system.*` hidden.
- Denied always: `$out`, `$merge`, `$where`, `$function`, `$accumulator`, admin stages (`$currentOp`, …).
- Masked fields come back as `"***"`; filtering/sorting/grouping on them, `$$ROOT`, `$$CURRENT`,
  `$objectToArray`, computed `$getField`, `$text` are denied on such connections. `schema` marks them `"masked": true`.

## Exit codes

`0` ok · `2` bad request (fix JSON/args) · `3` denied by policy · `4` database error · `5` daemon unreachable
