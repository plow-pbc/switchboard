# AGENTS.md

switchboard wakes live AI agent sessions with incoming chat messages and
routes their replies back to the chat. It is written in Rust.

## Code standard

Read [REVIEW.md](REVIEW.md) before writing code: it is the bar every change is
reviewed against (lean, readable Rust; no speculative abstraction).

This repository is public: follow the
[hygiene rules](REVIEW.md#public-repository-hygiene-every-pr-every-commit) in
every file, commit message and PR.

## Before pushing

Run these; CI runs the same and all must pass:

- `cargo fmt --check`: code uses the standard rustfmt style (`cargo fmt` fixes it).
- `cargo clippy --all-targets -- -D warnings`: no lint warnings, including the
  extra readability lints in `Cargo.toml`.
- `cargo test`: all tests pass.
- `cargo deny check`: dependencies have no known advisories and only the
  licences allowed in `deny.toml` (install with `cargo install cargo-deny`).

The Rust version is pinned in `rust-toolchain.toml`; rustup installs it.

## Review (maintainers)

```sh
knightwatch review <PR URL> --guidance "run cargo test and cargo clippy -- -D warnings and report whether both pass"
```
