# AGENTS.md

switchboard is a Rust MCP server that turns incoming chat messages into new
turns in your running coding agent and sends its replies back to the same chat.

## Standards

- Read [REVIEW.md](REVIEW.md) first: lean, readable Rust; no speculative
  abstraction.
- Public repo: follow the
  [hygiene rules](REVIEW.md#public-repository-hygiene-every-pr-every-commit) in
  every file, commit message, and PR.

## Before pushing

CI runs the same checks; all must pass (toolchain pinned in
`rust-toolchain.toml`):

- `cargo fmt --check` — standard rustfmt formatting (`cargo fmt` fixes it).
- `cargo clippy --all-targets -- -D warnings` — no warnings, including the
  readability lints in `Cargo.toml`.
- `cargo test` — all tests pass.
- `cargo deny check` — no advisories and only licences allowed in `deny.toml`
  (`cargo install cargo-deny`).
- `node --test plugin/switchboard/hooks/deliver.test.ts` — the plugin's hook
  against a stub Claude Code (Node 23.6 or later, which runs TypeScript).

## Review (maintainers)

```sh
knightwatch review <PR URL> --guidance "run cargo test and cargo clippy -- -D warnings and report whether both pass"
```
