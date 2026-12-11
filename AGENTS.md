# Harness Switch

## Maintainer rules: no vendor API, no tokens (account-ban risk, non-negotiable)

This project only ever interacts with the official harness CLIs, during development too. These rules bind every person, agent, script, test, scratch command and CI job.

1. Never send a request to a vendor endpoint yourself: no curl, wget, script or test code against Anthropic, OpenAI/ChatGPT, Google (cloudcode, generativelanguage, oauth2), Devin, or any usage/quota endpoint. Reading public docs and GitHub source is fine.
2. Never open, read, cat, grep, copy, parse, hash, log or print any credential store: a CLI's credentials or auth file, a token file, an OS keychain entry, a settings file that holds a token, or a token env var. Not even to see what is in it. Signed-in state comes only from the CLI's own status output or its own error.
3. Read usage only through the CLI itself: its own commands, its own output, its statusline input, or its own limit-reached messages. If a CLI exposes usage only through a token-backed endpoint, Harness Switch shows no usage for it and switches on the CLI's own limit message.
4. Never run CLIProxyAPI, any proxy or a MITM against a real account, and never point a `*_BASE_URL` or `HTTPS_PROXY` anywhere, including to record fixtures. Compatibility fixtures come from upstream source, tests and docs only.
5. Live tests start the real CLI normally, with a tiny prompt and nothing in between, on as few accounts and runs as possible.

Harness Switch is a process wrapper. It gives AI agents running in T3 Code one entry per AI harness CLI (Claude Code, Codex and Antigravity), starts the real CLI on the subscription account with the most usage left, and switches accounts when one hits its limit. The wrapper is `crates/harness-switch`. The local read-only usage API, `crates/harness-switch-api`, serves the recorded usage in the CLIProxyAPI management shape; see [01_architecture.md](docs/internals/01_architecture.md).

**Hard rule: never touch the credentials or the traffic.** Harness Switch only picks a per-account CLI home folder and starts the official CLI. It never reads, copies, logs, or passes a token, and never touches or rewrites a request. The maintainer's one exception: on an added Claude Code account the wrapper reads a caller's `--settings` file, which may hold a key, and passes a private merged copy (see [01_architecture.md](docs/internals/01_architecture.md)). The wrapper opens no sockets and makes no network connection. Only `crates/harness-switch-api` listens, on loopback, and it never makes an outbound connection. If a change seems to need any of this, or an exception in `deny.toml` or `scripts/policy-check.sh`, stop and get a human sign-off.

## A note from the maintainer

I like ambitious ideas, simple systems, and software that feels obvious. Do not preserve complexity just because it already exists. Do not introduce machinery because it looks architecturally impressive. Understand the real constraint, then fight for the smallest model that makes the correct behavior unsurprising.

Channel both "measure twice, cut once" and "yagni". Fight scope creep. Try to honor the dev's intent in both a minimal and realistic fashion.

The rest of this document is meant to help you navigate the codebase and make changes effectively. Think of these instructions less as "hard rules", more as "good defaults". The developer's preferences should be able to override anything here.

## Rules and what enforces them

When an agent repeats a mistake, add a check and a row here, not another paragraph. A rule marked "prose only" has nothing that fails when it is broken.

| Rule | Enforced by |
| ---- | ----------- |
| No vendor hostname or credential file name in `crates/*/src` or `crates/*/tests` | `scripts/policy-check.sh` (`make policy`, CI Lint) |
| No HTTP client, TLS or async-network crate; `tiny_http` only in `harness-switch-api` | `deny.toml` (`cargo deny check`, CI Lint) and `scripts/policy-check.sh` |
| No socket type in the wrapper's source | `scripts/policy-check.sh` |
| The wrapper, the CLI it starts and the usage API make no `connect()` call and touch no account home | strace tests in `crates/harness-switch/tests/e2e/isolation.rs` and `crates/harness-switch-api/tests/binary.rs`, which fail in CI when strace is missing |
| No `unsafe`; no `unwrap`, `dbg!`, `todo!` or `unimplemented!` outside tests | `[workspace.lints]` in `Cargo.toml`, `clippy.toml`, clippy `-D warnings` |
| No dead code in the wrapper library | `crates/harness-switch/src/lib.rs` exports only what the usage API and the tests import, so `dead_code` fails clippy |
| Every CI job gates the required `Check` status | `.github/scripts/workflow-policy.test.cjs` |
| Workflows pin actions to a commit SHA, declare permissions, give secrets to steps only, and never write and run project code in one job | `.github/scripts/workflow-policy.test.cjs` |
| PR evidence is uploaded to GitHub, never committed | CI Lint, "Reject repository-owned PR assets" |
| The wrapper builds and its tests pass on Linux, macOS and Windows | CI test matrix |
| Never commit a real account name, token, or machine path, in code, tests, fixtures, docs, or PR text. Config and secrets never live in this repo | prose only |
| Every account pick and switch has a log line that names the account by label, never a token or a path inside its folder | prose only |
| Tests never start a real harness CLI and never see the user's homes | `a_sandboxed_command_finds_only_the_fake_cli_and_no_home_of_the_user` in `crates/harness-switch/tests/e2e/sandbox.rs` |
| Every `deny.toml` exception says why | `scripts/policy-check.sh` |
| A flaky test is fixed, never retried | `scripts/policy-check.sh` |
| Never kill a process you found by pattern, and never detach one | prose only; see below |

## Terminology

Say "the maintainer" for the person who runs and owns the project and "the user" for a person who runs the wrapper. Do not put personal names, handles, or emails in code or docs.
- Domain terms (harness, account, CLI home, wrapper, switch): [00_glossary.md](docs/internals/00_glossary.md).

## The ways to hurt yourself

1. **Killing by pattern.** Never `pkill -f`, `pgrep | kill`, or `kill` a PID you found by matching a name, path, or worktree string. Your own agent process has this worktree's path in its argv, and this machine runs several other dev servers at once. Kill only a PID you captured at spawn, or the owner of your port from `ss -H -ltnp` after confirming `/proc/<pid>/cwd` is your worktree.
2. **Touching credentials.** A token in a log line, a fixture, or a child's argv is a leak once the repo is public. The wrapper sets the per-account CLI home folder and starts the CLI. It never reads what is inside.
3. **Platform assumptions.** The wrapper runs on Linux, macOS and Windows. A hard-coded path separator, a shell-only command, or a Unix-only signal fails the other two in CI.

## Hit every surface

The most common defect in this repo is a change that works on the path you tested and is missing everywhere else. Before calling wrapper work done, walk this list and say which entries applied:

- **Platforms.** A change to paths, environment or process spawning works on Linux, macOS and Windows.
- **Logs.** A new pick or switch path logs the account by label.
- **Glossary.** A new domain term joins [00_glossary.md](docs/internals/00_glossary.md).
- **Docs.** Check whether the change makes existing guidance inaccurate. Follow the documentation rules in [docs/README.md](docs/README.md).

## Dev servers and test data

See [00_development.md](docs/operations/00_development.md) for toolchain, commands, and running the wrapper locally. Agent-specific rules:

- **Accounts:** Run the wrapper against scratch account folders and the `hs-fake-cli` stub, never your real CLI homes. The `test-harness-switch` skill has the exact steps.
- **Process lifecycle:** Start dev servers, and builds from your own shell so they exit with your session—never detach with `systemd-run`, `nohup`, `setsid`, or `tmux` unless asked. Stop background tasks with your harness's own stop.
- **Extra checkouts:** Put `git worktree add` next to this worktree, not in `/tmp`, and remove it when done.

## Verifying

- The pre-commit hook, which `make setup` installs, runs `cargo fmt --check` and clippy. Before you push, run `cargo test -p <crate>` for each crate you touched. **Do not run `cargo test --workspace`, `make test` or `make check` unless asked.** CI owns the full suite.
- Iterate with `cargo test -p <crate> <name>` for one test and `cargo check -p <crate>` for the type check.
- Proof of a fix is not automatically a permanent test: commit a new test only when it clears the keep bar in [15_testing.md](docs/internals/15_testing.md) (zero new tests is valid, and almost never add a new standalone test file for a single bug fix). Follow [15_testing.md](docs/internals/15_testing.md).
- Give user-visible wrapper changes one integrated pass with the `test-harness-switch` skill (primary agent only; subagents do not launch dev servers). Report the exact command you ran, the placeholder setup you used, and the output it produced.

## Pull requests

- Never make a PR unless the developer explicitly asks you to do so.
- Title and body follow [.github/pull_request_template.md](.github/pull_request_template.md). End the body with the model and harness that did the work.
- One request is one PR. Split only when asked. Outside contributions follow [CONTRIBUTING.md](CONTRIBUTING.md#one-problem).
- When babysitting: watch the PR with your forge tooling and end your turn. Do not poll or sleep. Verify each bot finding against the source, fix real ones, dismiss false positives with a written reason. Stay quiet when nothing is new; stop when bots are green on the latest commit.

## Plans and work artifacts

- Do not commit implementation plans, research notes, or agent scratch files (keep temporary material outside the worktree).
- Track active maintainer work in its GitHub issue or project item; external proposals belong in Ideas discussions. A merged PR is the implementation record.

## Internal docs by area

Read the matching doc before changing code in that area. [docs/README.md](docs/README.md) lists every doc and holds the rules for writing them.

| Area | Read first |
| ---- | ---------- |
| Architecture, credentials and network | [00_glossary.md](docs/internals/00_glossary.md), [01_architecture.md](docs/internals/01_architecture.md) |
| Testing | [15_testing.md](docs/internals/15_testing.md) |
| Scripts | [17_scripts.md](docs/internals/17_scripts.md) |

## Taste

- Each binary is one crate with a small pure core and a thin edge for I/O. Put decisions in pure functions that tests can call, and keep the clock, the filesystem, and process spawning at the edge.
- Share code between crates only after the second crate needs it. Until then, copy a few lines instead of adding a shared crate.
- Inferred types over annotations.
- Security matters, but do not over-index on dev-mode or maintainer-only features. Read [SECURITY.md](SECURITY.md) before auditing or triaging reports.
- If a rule here fights the task in front of you, say so loudly and get a human sign-off before breaking it.
