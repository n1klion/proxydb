## What and why

<!-- Link the issue: Closes #123 -->

## How it was tested

<!-- Unit tests, manual run against MongoDB (version), commands used -->

## Checklist

- [ ] `cargo fmt --check`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo test` pass
- [ ] Tests added/updated (validation/masking/allowlist changes include tests for the bypass they prevent)
- [ ] No new way to modify data, run server-side code or pass raw commands
- [ ] Docs updated if behavior changed (README, `guide.md`, command help, `skills/proxydb/SKILL.md`)
