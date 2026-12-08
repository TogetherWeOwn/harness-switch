---
title: Project Conventions
model: gpt-6-1-sol
reasoning: low
input: incremental
tools:
  - browse_code
  - modify_pr
include:
  - "**/*.rs"
exclude:
  - "**/tests/**/*.rs"
requires:
  - Check
maxBudgetPerRun: 5
maxBudgetPerPR: 25
conclusion: neutral
showToolCalls: true
---

# Project conventions review

Flag any change that breaks one of these:

- **Hard rule.** No code reads, copies, logs, or passes a token, or touches or rewrites a request. The wrapper (`crates/harness-switch`) opens no sockets and uses no HTTP client crate. Only `crates/harness-switch-api` may listen, and it makes no outbound connection.
- **No `unwrap()`, `unsafe`, `dbg!`, `todo!` or `unimplemented!`** in non-test code (the workspace lints deny or forbid them).
- **Portable.** Paths, environment and process spawning work on Linux, macOS and Windows.
- **Placeholders.** Tests and docs carry no real token, account name, or machine path.
