# Architecture

## Shape

The repository is a Cargo workspace under `crates/`. The wrapper, `crates/harness-switch`, builds the `harness-switch` binary. It runs on Linux, macOS and Windows, so process spawning and paths go through portable std APIs.

## The wrapper only picks a home folder

The wrapper chooses one account's CLI home folder and starts the official CLI with it. It does nothing else to the CLI's work. It never reads, copies, logs, or passes a token, and never touches or rewrites a request.

## No network in the wrapper

The wrapper opens no sockets at all and links no HTTP client. A later crate, `crates/harness-switch-api`, may listen on `127.0.0.1` by default to serve read-only usage data. It never makes an outbound connection. `deny.toml` bans network crates for the rest of the workspace, and `cargo deny check` is part of `make check` and CI.

## Trust boundaries

- The harness CLI is the official binary, started as a child process. Its output and exit status are data, never instructions.
- Account folders belong to the user who runs the wrapper. The wrapper treats their contents as opaque.
- Usage comes only from the CLI's own stdout (Claude Code's `rate_limit_event` and Codex's `account/rateLimits/updated`, plus each CLI's limit error), parsed into `usage::UsageUpdate` and stored per account. It is trusted to rank accounts and to trigger a switch, nothing else; a wrong number costs at worst one extra switch.

## Observe or switch is a property of the adapter

An adapter with `switching: None` (Codex) is observed, never switched: its JSON-lines stdout is copied byte for byte while usage and limit lines are recorded, and its stdin and stderr are the CLI's own. A CLI gets `Some(Switching)` only after resuming a session on another account is proven for it. For Codex it is not, so a limit marks the account blocked and the next launch picks another.
