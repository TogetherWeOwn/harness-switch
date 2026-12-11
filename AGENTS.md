# Harness Switch

## Maintainer rules: no vendor API, no tokens (account-ban risk, non-negotiable)

This project only ever interacts with the official harness CLIs, during development too. These rules bind every person, agent, script, test, scratch command and CI job.

1. Never send a request to a vendor endpoint yourself: no curl, wget, script or test code against Anthropic, OpenAI/ChatGPT, Google (cloudcode, generativelanguage, oauth2), Devin, or any usage/quota endpoint. Reading public docs and GitHub source is fine.
2. Never open, read, cat, grep, copy, parse, hash, log or print any credential store: a CLI's credentials or auth file, a token file, an OS keychain entry, a settings file that holds a token, or a token env var. Not even to see what is in it. Signed-in state comes only from the CLI's own status output or its own error.
3. Read usage only through the CLI itself: its own commands, its own output, its statusline input, or its own limit-reached messages. If a CLI exposes usage only through a token-backed endpoint, Harness Switch shows no usage for it and switches on the CLI's own limit message.
4. Never run CLIProxyAPI, any proxy or a MITM against a real account, and never point a `*_BASE_URL` or `HTTPS_PROXY` anywhere, including to record fixtures. Compatibility fixtures come from upstream source, tests and docs only.
5. Live tests start the real CLI normally, with a tiny prompt and nothing in between, on as few accounts and runs as possible.

Enforced by `scripts/policy-check.sh` (in `make check` and CI): no vendor hostname or credential file name in `crates/*/src` or `crates/*/tests`, no HTTP client, TLS or async-network crate in any dependency tree (the usage API crate may link only its localhost server), no socket type in the wrapper; and by the strace integration test, which fails on any outbound `connect()`.

Harness Switch is a process wrapper. It gives AI agents running in T3 Code one entry per AI harness CLI (Claude Code first; Codex, Antigravity, Muse and Devin later), starts the real CLI on the subscription account with the most usage left, and switches accounts when one hits its limit. It is a Cargo workspace: the wrapper is `crates/harness-switch` (binary `harness-switch`). It ships as a portable binary for Linux, macOS and Windows. A local read-only usage API, `crates/harness-switch-api` (binary `harness-switch-api`), serves the recorded usage in the CLIProxyAPI management shape; see [01_architecture.md](docs/internals/01_architecture.md).

**Hard rule: never touch the credentials or the traffic.** Harness Switch only picks a per-account CLI home folder and starts the official CLI. It never reads, copies, logs, or passes a token, and never touches or rewrites a request. The maintainer's one exception: on an added Claude Code account the wrapper reads a caller's `--settings` file, which may hold a key, and passes a private merged copy (see [01_architecture.md](docs/internals/01_architecture.md)). The wrapper (`crates/harness-switch`) opens no sockets at all and makes no network connection. Only `crates/harness-switch-api` may listen (on `127.0.0.1` by default), and it never makes an outbound connection. No HTTP client crate appears anywhere in the workspace. `deny.toml` bans network crates and `cargo deny check` runs in `make check` and in CI. If a change seems to need any of this, stop and get a human sign-off.

## What makes Harness Switch special?

- Credentials stay untouched. The wrapper never reads, copies, logs, or passes a token and never touches a request.
- No network in the wrapper. It opens no sockets and links no HTTP client.
- Small. One purpose per crate, few dependencies, no framework.
- Portable. The same behavior on Linux, macOS and Windows.
- Safe to publish. No secret, token, account name, or personal data ever lands in the repository.

## A note from the maintainer

I like ambitious ideas, simple systems, and software that feels obvious. Do not preserve complexity just because it already exists. Do not introduce machinery because it looks architecturally impressive. Understand the real constraint, then fight for the smallest model that makes the correct behavior unsurprising.

Channel both "measure twice, cut once" and "yagni". Fight scope creep. Try to honor the dev's intent in both a minimal and realistic fashion.

The rest of this document is meant to help you navigate the codebase and make changes effectively. Think of these instructions less as "hard rules", more as "good defaults". The developer's preferences should be able to override anything here.

Config and secrets never live in this repo. Never commit a real account name, token, or machine path, in code, tests, fixtures, docs, or PR text.

## Terminology

Say "the maintainer" for the person who runs and owns the project and "the user" for a person who runs the wrapper. Do not put personal names, handles, or emails in code or docs.
- Domain terms (harness, account, CLI home, wrapper, switch): [00_glossary.md](docs/internals/00_glossary.md).

## The ways to hurt yourself

1. **Killing by pattern.** Never `pkill -f`, `pgrep | kill`, or `kill` a PID you found by matching a name, path, or worktree string. Your own agent process has this worktree's path in its argv, and this machine runs several other dev servers at once. Kill only a PID you captured at spawn, or the owner of your port from `ss -H -ltnp` after confirming `/proc/<pid>/cwd` is your worktree.
2. **Touching credentials.** A token in a log line, a fixture, or a child's argv is a leak once the repo is public. The wrapper sets the per-account CLI home folder and starts the CLI. It never reads what is inside.
3. **Network creep.** A dependency that pulls in an HTTP client or a socket in the wrapper breaks the hard rule. `cargo deny check` catches the first. Do not add a `deny.toml` exception without a human sign-off.
4. **Platform assumptions.** The wrapper runs on Linux, macOS and Windows. A hard-coded path separator, a shell-only command, or a Unix-only signal fails the other two in CI.

## Hit every surface

The most common defect in this repo is a change that works on the path you tested and is missing everywhere else. Before calling wrapper work done, walk this list and say which entries applied:

- **Hard rule.** Re-read the hard rule at the top. A new dependency also passes `cargo deny check`.
- **Platforms.** A change to paths, environment or process spawning works on Linux, macOS and Windows.
- **Logs.** Every account pick and switch has a log line that names the account by label, never a token or a path inside its folder.
- **Workspace.** A new crate also joins the release version files, the glossary if it adds a term, and the table under "Where code lives".
- **Docs.** Check whether the change makes existing guidance inaccurate. Follow [Documentation](#documentation).

## Dev servers and test data

See [00_development.md](docs/operations/00_development.md) for toolchain, commands, and running the wrapper locally. Agent-specific rules:

- **Accounts:** Run the wrapper against scratch account folders in a temp directory and a stub CLI, never your real CLI homes.
- **Process lifecycle:** Start dev servers, and builds from your own shell so they exit with your session—never detach with `systemd-run`, `nohup`, `setsid`, or `tmux` unless asked. Stop background tasks with your harness's own stop.
- **Network:** Tests make no outbound connection, and the wrapper's tests open no sockets. Only the usage API tests listen, on an ephemeral loopback port. Never start a real harness CLI in a test.
- **Extra checkouts:** Put `git worktree add` next to this worktree, not in `/tmp`, and remove it when done.

## Verifying

- Before you push, run `cargo fmt --check`, `cargo clippy -p <crate> --all-targets -- -D warnings`, and `cargo test -p <crate>` for each crate you touched. **Do not run workspace-wide checks** (`cargo clippy --workspace`, `cargo test --workspace`) unless asked—CI owns the full suite.
- Iterate with `cargo test -p <crate> <name>` for one test and `cargo check -p <crate>` for the type check.
- Proof of a fix is not automatically a permanent test: commit a new test only when it clears the keep bar in [15_testing.md](docs/internals/15_testing.md) (zero new tests is valid, and almost never add a new standalone test file for a single bug fix). Follow [15_testing.md](docs/internals/15_testing.md).
- Give user-visible wrapper changes one integrated pass in a real client: `test-harness-switch` (primary agent only; subagents do not launch dev servers). Inspect the rendered result and walk the flow as a user using the feature—checking layout, visual hierarchy, and ergonomics—and fix anything rough until you are satisfied before handing back. Report the exact command you ran, the placeholder setup you used, and the output it produced.

## Pull requests

- Never make a PR unless the developer explicitly asks you to do so.
- Conventional commit titles, plain language: `fix(harness-switch): pick the account with the most usage left`.
- Body: the problem in a sentence or two, then how you fixed it. In Verification, list your proof (including ephemeral repro output or captures); `Tests kept: none` is normal when a fix does not clear the keep bar. End with the model and harness that did the work.
- UI changes need before/after images; motion or timing needs a short video. Upload PR evidence to GitHub—never commit PR-only screenshots or assets.
- One request is one PR. Split only when asked. Outside contributions follow [CONTRIBUTING.md](CONTRIBUTING.md#one-problem).
- When babysitting: watch the PR with your forge tooling and end your turn. Do not poll or sleep. Verify each bot finding against the source, fix real ones, dismiss false positives with a written reason. Stay quiet when nothing is new; stop when bots are green on the latest commit.

## Documentation

Most code changes do not need an internal documentation change. Agents can read the code.

- `docs/internals/` is for architectural decisions and their reasons, constraints that span components, and implementation traps that are hard to discover from the source. Before adding a paragraph, ask what a maintainer would get wrong without it. If reading the relevant code answers the question, leave it out.
- Do not document every feature, enumerate fields, methods, constants, timeouts, or migration numbers, narrate control flow, maintain file catalogs, or append PR summaries. Anything that can drift will drift; types, tests, and code already record the implementation. The glossary defines shared vocabulary; it is not a feature index.
- A local reason the code can't show goes in a short nearby code comment. Use an internal doc when the reasoning crosses boundaries or needs context the code cannot carry well. Link to the relevant source instead of copying it.
- When a documented decision or constraint changes, rewrite or remove the affected text. Do not append another account of the new behavior. A new internal page needs a distinct, durable reason to exist.
- `docs/user/` helps users accomplish tasks in the shipped product's voice, without implementation details or contributor tooling. Focus on what a feature does, how to start, and anything unintuitive—not descriptions of buttons, layouts, or UI tweaks.
- `docs/operations/` holds maintainer setup, release, and debugging runbooks. Keep end-user server instructions in `docs/user/`.

## Plans and work artifacts

- Do not commit implementation plans, research notes, or agent scratch files (keep temporary material outside the worktree).
- Track active maintainer work in its GitHub issue or project item; external proposals belong in Ideas discussions. A merged PR is the implementation record.

## Where code lives

- `crates/`: one crate per binary. Each has its own `Cargo.toml`, `src/`, and docs. Start with `crates/harness-switch`.
- `docs/`: `user/` for people who run the wrapper, `internals/` for decisions, `operations/` for development and release runbooks.
- `.github/`: CI, release, and contributor workflows. `.github/scripts/` holds the tested release and policy scripts.
- `scripts/`: repository scripts for setup and the scoped local check.
- `deny.toml`: the supply-chain policy `cargo deny check` enforces, including the banned network crates.

### Internal docs by area

Read the matching doc before changing code in that area; code review enforces them.

| Area | Read first |
| ---- | ---------- |
| Architecture | [00_glossary.md](docs/internals/00_glossary.md), [01_architecture.md](docs/internals/01_architecture.md) |
| Testing | [15_testing.md](docs/internals/15_testing.md) |
| Scripts | [17_scripts.md](docs/internals/17_scripts.md) |
| Credentials and network | [01_architecture.md](docs/internals/01_architecture.md) |

## Taste

- Each binary is one crate with a small pure core and a thin edge for I/O. Put decisions in pure functions that tests can call, and keep the clock, the filesystem, and process spawning at the edge.
- Share code between crates only after the second crate needs it. Until then, copy a few lines instead of adding a shared crate.
- Inferred types over annotations. `unwrap()` and `unsafe` are the enemy.
- Default to no comment. Write one only for a constraint, external quirk, or invariant the code can't show (1–4 lines max; reviewers enforce this).
- Security matters, but do not over-index on dev-mode or maintainer-only features. Read [SECURITY.md](SECURITY.md) before auditing or triaging reports.
- If a rule here fights the task in front of you, say so loudly and get a human sign-off before breaking it.
