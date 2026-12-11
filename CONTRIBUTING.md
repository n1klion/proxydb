# Contributing

## Issues

- **Bugs** and **feature requests** are tracked in [issues](https://github.com/n1klion/proxydb/issues) — use the templates.
- **Security problems** (a way to write data, run JavaScript, bypass the allowlist or masking, or leak credentials):
  report them privately via [GitHub security advisories](https://github.com/n1klion/proxydb/security/advisories/new),
  not in a public issue.
- Never paste connection strings, passwords or real data into issues; redact audit-log lines.

## Pull requests

`main` is protected: every change lands through a pull request with green CI.

1. Branch from `main` (`feat/…`, `fix/…`, `docs/…`).
2. Keep the change focused; link the issue (`Closes #123`).
3. Before pushing:
   ```sh
   cargo fmt --check
   cargo clippy --all-targets --all-features -- -D warnings
   cargo test
   ```
4. Add tests. Anything touching validation, masking or the allowlist needs tests for the attack it prevents
   (see `crates/mongo/src/validate.rs`, `crates/clickhouse/src/validate.rs`).
5. Update docs when behavior changes: `README.md`, `crates/cli/src/guide.md` (shown by `proxydb guide`),
   command help in `crates/cli/src/main.rs`, and `skills/proxydb/SKILL.md`.

## Ground rules

- The daemon is the security boundary; the CLI is untrusted. Validate in the daemon.
- No write paths: never add operations that modify data or pass raw commands through.
- When in doubt, deny and explain in the error message what the agent can do instead.
- New backends live in their own crate and implement `proxydb_core::Connection`.
- `crates/clickhouse/src/lexer.rs` is a literal port of ClickHouse's lexer; keep it in sync with upstream
  (`src/Parsers/Lexer.cpp`) rather than "improving" it — the validator must tokenize exactly like the server.
