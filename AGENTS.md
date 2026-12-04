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

Run `cargo test` and `cargo clippy -- -D warnings`; both must pass.

## Review (maintainers)

```sh
knightwatch review <PR URL> --guidance "run cargo test and cargo clippy -- -D warnings and report whether both pass"
```
