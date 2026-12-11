# proxydb — read-only database access for agents

`proxydb` lets you query databases WITHOUT credentials. A daemon (`proxydbd`)
started by the user holds the credentials and only executes read-only requests.
You cannot modify data: there are no write commands; for MongoDB write stages
(`$out`, `$merge`) and server-side JavaScript (`$where`, `$function`,
`$accumulator`) are rejected; for ClickHouse only read-only SQL runs (with `readonly=1`).

Do not look for credentials, config files or the keychain — use this CLI.

## Getting oriented

    proxydb status                       # is the daemon up?
    proxydb connections                  # configured aliases (e.g. prod, stage)
    proxydb mongo dbs                    # databases on the default connection
    proxydb mongo --conn stage dbs       # ... on another connection
    proxydb mongo collections app
    proxydb mongo schema app users       # field paths, types, presence (from a sample)
    proxydb mongo indexes app users
    proxydb mongo stats app users
    proxydb ch databases                 # ClickHouse (alias: proxydb clickhouse)
    proxydb ch tables app
    proxydb ch describe app events       # engine, sorting/partition keys, size, columns

## Querying (MongoDB)

Arguments that take JSON use MongoDB **Extended JSON** (strict JSON, keys quoted):

    ObjectId  -> {"$oid": "65a1f0c2e4b0a1b2c3d4e5f6"}
    Date      -> {"$date": "2024-05-01T00:00:00Z"}
    Long      -> {"$numberLong": "123"}
    Decimal   -> {"$numberDecimal": "1.5"}
    Regex     -> {"$regex": "^abc", "$options": "i"}

Wrap JSON in single quotes in the shell. A JSON argument may also be `@path/to/file.json`
or `-` to read from stdin (useful for long pipelines).

    proxydb mongo find app users -f '{"age": {"$gte": 18}}' -p '{"name": 1, "email": 1}' -s '{"createdAt": -1}' -l 5
    proxydb mongo find-one app users -f '{"_id": {"$oid": "65a1f0c2e4b0a1b2c3d4e5f6"}}'
    proxydb mongo count app orders -f '{"status": "paid"}'
    proxydb mongo count app orders --estimated
    proxydb mongo distinct app orders status -f '{"createdAt": {"$gte": {"$date": "2024-01-01T00:00:00Z"}}}'
    proxydb mongo aggregate app orders '[{"$match": {"status": "paid"}}, {"$group": {"_id": "$userId", "total": {"$sum": "$amount"}}}, {"$sort": {"total": -1}}]' -l 10
    proxydb mongo explain find app users -f '{"email": "a@b.c"}'
    proxydb mongo explain aggregate app orders '[{"$match": {"status": "paid"}}]' --verbosity executionStats

## Querying (ClickHouse)

    proxydb ch query "SELECT event, count() AS n FROM app.events GROUP BY event ORDER BY n DESC" -l 10
    proxydb ch query "SELECT * FROM events WHERE user_id = {uid:UInt64} ORDER BY ts DESC" -d app -p uid=42
    proxydb ch query "SELECT ..." --format table          # json (default) | jsonl | csv | tsv | table
    proxydb ch query @query.sql --all --format csv
    proxydb ch explain "SELECT count() FROM app.events WHERE ts > now() - INTERVAL 1 DAY" --kind estimate

- One statement per call: `SELECT`/`WITH`, `SHOW`, `DESCRIBE`, `EXISTS`, `EXPLAIN`.
- Use `{name:Type}` placeholders with `-p name=value` instead of pasting values into SQL.
- `-d/--db` sets the default database for unqualified table names.
- 20 rows by default (`note:` on stderr when more exist): `-l N`, `--all`, or `LIMIT`/`OFFSET`.
- Every query has a time limit (connection default, often 60 s); `--timeout SECS` up to the configured maximum.
  ClickHouse tables can be huge: check `describe` (total_rows), filter on the sorting/partition key,
  aggregate on the server, and use `explain --kind estimate` before scanning big tables.
- Denied: writes/DDL, `SYSTEM`, `KILL`, `SET`, `INTO OUTFILE`, `FORMAT` and `SETTINGS` clauses (use
  `--format`/`--timeout`), and functions reaching outside the server (`file`, `url`, `s3`, `remote`,
  `cluster`, `mysql`, `postgresql`, `executable`, ...).
- Output: `{columns, rows}` is rendered per `--format`; Int128/256 and Decimal values are strings.

## Dumping data for local work

(MongoDB only for now.) `proxydb mongo dump` writes collections in **mongodump format** (`<out>/<db>/<coll>.bson` +
`<coll>.metadata.json` with indexes and options), so the user can restore them into a LOCAL
database with `mongorestore`. proxydb itself never writes to any database.

    proxydb mongo stats app orders                                    # check size first
    proxydb mongo dump app -c products -c orders             # -> ./dump/app/
    proxydb mongo dump app --gzip -o /tmp/dev-dump                    # all accessible collections
    proxydb mongo dump app -c events -f '{"createdAt": {"$gte": {"$date": "2024-06-01T00:00:00Z"}}}' -l 10000
    proxydb mongo dump app -c orders --format json                    # JSON Lines for mongoimport

stdout is a JSON summary with per-collection counts and a ready `restore` command, e.g.

    mongorestore --uri mongodb://localhost:27017 --nsInclude 'app.*' dump
    mongorestore --uri mongodb://localhost:27017 --gzip --nsFrom 'app.*' --nsTo 'app_local.*' /tmp/dev-dump

Masked fields are dumped as "***" (unique indexes on them become non-unique); views are dumped as
plain collections. Only suggest/run the restore against a local database (localhost / docker).

## Output

- stdout: compact JSON (Extended JSON, relaxed for Mongo). Add `--pretty` for indented output.
  - find/aggregate/distinct/dbs/collections/indexes -> JSON array
  - find-one -> object or null; count -> number
- Like mongosh, `find` and `aggregate` return the first 20 documents by default.
  If more exist, a `note:` line on stderr tells you how to get the next page
  (`--skip N`), or use `-l/--limit N` / `--all`.
- Prefer projections, `$limit`, `count` and `$group` over pulling whole collections.

## Errors (stderr, `error [kind]: message`) and exit codes

    0  success
    2  bad_request — fix the arguments/JSON and retry
    3  denied      — forbidden by policy (write, JS, not in allowlist, masked field, denied SQL); do not try to work around it
    4  backend     — the database returned an error (syntax, unknown column, timeout, permissions)
    5  internal    — daemon unreachable or proxy error; ask the user to start `proxydbd run`

## Policy you may encounter (MongoDB)

- Allowlist: only some databases/collections may be visible; `dbs`/`collections` show only accessible ones.
- Masked fields: values are returned as "***". Masked fields cannot be used in
  filters, sorts, projections or pipeline expressions, and whole-document tricks
  (`$$ROOT`, `$$CURRENT`, `$objectToArray`, computed `$getField`, `$text`) are
  denied on such connections. `schema` marks them with "masked": true.
- `system.*` collections are hidden unless explicitly allowed.
