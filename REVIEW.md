# Review instructions — switchboard

What is different about reviewing this repo: the operating point and the
calibration below. The universal review policy is prepended by knightwatch to
every reviewer and is not restated here.

## First priority: keep complexity down

We're iterating fast toward product-market fit with few users, so simple code
comes first. Flag:
- feature creep and over-engineering: anything the change doesn't need;
- repeated logic or facts that could have one owner (keep it DRY);
- new conditionals and special cases where one general path would do;
- regex or keyword rules that judge meaning: prefer a reusable model decision,
  even at extra cost or latency.

## Product context

- **Stage:** early and pre-PMF. A small number of users; often a single
  operator. Iteration speed matters more than hardening for scale.
- **Public from the first commit.** This repository is open source. Every
  change is read by people outside the team.
- **Origin of the code:** much of it is lifted from a larger codebase. Lifted
  code is expected to be simplified to what this repo needs, not copied
  verbatim.
- **No security model by design:** switchboard runs with the user's own
  authority and adds no auth, trust or approval steps; don't ask for them.
  Record the exposure as a known limit instead.

## What good code looks like here

The bar is lean, readable, teachable Rust: code a newcomer could learn Rust
from. Specifically:

- Plain control flow, small functions with one job, names that say what a
  thing is. Prefer the standard library and the obvious idiom over a clever
  one.
- No speculative abstraction: no traits, generics, builders, feature flags or
  configuration with a single caller or no caller yet.
- Error handling that reads clearly: `?` and a short, specific message beat
  layered error types nobody matches on.
- Comments explain why, not what. Code that needs a paragraph to explain is a
  candidate for simplification.
- **Prefer an unhandled edge case over hard-to-read code.** A guard for a case
  the intent never asked for is a cost, not a feature. Leave the edge case out
  (or note it in one line) rather than complicate the main path.

## Severity calibration

- **Overengineering and unclear code are `[medium]` at least, never
  `[low]`.** That covers: an abstraction with one implementation, a layer
  that only forwards, defensive handling for impossible states, code a reader
  cannot follow on first read, and lifted code that brings along machinery
  this repo does not use. Raise the subtractive fix: delete, inline,
  collapse.
- An overbuilt change that would set a pattern others copy is `[blocking]`.
- Missing handling for a rare edge case, when adding it would cost
  readability, is not a finding.
- Cumulative growth across review rounds is a signal: prefer fixes that
  remove lines.

## Public repository hygiene (every PR, every commit)

Treat each of these in the diff, commit messages or PR text as `[blocking]`:

- secrets of any kind: tokens, keys, passwords, connection strings, private
  URLs with credentials;
- personal data: real people's names, email addresses, phone numbers, chat or
  user IDs, handles of private accounts;
- internal references: names of private repositories, internal hostnames or
  paths, internal ticket links, or details of private systems.

A contributor's own git author identity and their `Signed-off-by` and
`Co-Authored-By` trailers are exempt.

Test fixtures and examples use obviously fake values (`example.com`,
`555-0100`, `user-123`).

## Review posture

- Review against the PR's stated goal; don't ask for features it didn't set
  out to build.
- A finding comes with the smaller version of the code, not only the problem.

## Repository charter
Let coding agents answer in the chat where a request arrived.
Keep provider adapters, message delivery, wake notifications and shared reply guidance here.
Put session management in kitchen and agent-specific reply rules in agent definitions.
Personal routing preferences belong in the owner’s private configuration.
