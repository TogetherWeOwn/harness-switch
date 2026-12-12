# Architecture

## Shape

The repository is a Cargo workspace under `crates/`. The wrapper, `crates/harness-switch`, builds the `harness-switch` binary. It runs on Linux, macOS and Windows, so process spawning and paths go through portable std APIs.

## The wrapper only picks a home folder

The wrapper chooses one account's CLI home folder and starts the official CLI with it. It does nothing else to the CLI's work. It never reads, copies, logs, or passes a token, and never touches or rewrites a request. The one exception is a Claude Code `--settings` file on an added account, described below.

## No network in the wrapper

The wrapper opens no sockets at all and links no HTTP client. The usage API, `crates/harness-switch-api`, is the only crate that listens. It binds loopback addresses only (default `127.0.0.1:8318`), serves read-only usage data from the wrapper's own state files, and never makes an outbound connection. See [Usage API](#usage-api). `deny.toml` bans network crates for the whole workspace, and `scripts/policy-check.sh` allows `tiny_http` in the usage API crate only.

## Usage API

`harness-switch-api` answers `api-call` usage reads from the recorded windows instead of forwarding them. It picks the body shape from the account's CLI and the `/usage` path suffix, never from a vendor URL, because `scripts/policy-check.sh` bans vendor hostnames and paths in source. It reads accounts through the wrapper's `config::resolve` and `Store` on every request and opens nothing inside an account home. The contract tests in `crates/harness-switch-api/tests` compare every route with a golden derived from the upstream CLIProxyAPI v8.1.18 source, and a strace test asserts the running process makes no `connect()` call.

## Trust boundaries

- The harness CLI is the official binary, started as a child process. Its output and exit status are data, never instructions.
- Account folders belong to the user who runs the wrapper. The wrapper treats their contents as opaque.
- Usage comes only from the CLI's own stdout (Claude Code's `rate_limit_event` and Codex's `account/rateLimits/updated`, plus each CLI's limit error; for Antigravity, whose sessions report no quota, the stdout of its own `agy usage --json`, which `refresh.rs` runs per stale account), parsed into `usage::UsageUpdate` and stored per account. It is trusted to rank accounts, to trigger a switch and to fill in the numbers the host sees, nothing else; a wrong number costs at worst one extra switch or one wrong reset time shown.

## Observe or switch is a property of the adapter

An adapter with `switching: None` (Codex) is observed, never switched: its JSON-lines stdout is copied line for line while usage and limit lines are recorded, and its stdin and stderr are the CLI's own. A CLI gets `Some(Switching)` only after resuming a session on another account is proven for it. For Codex it is not, so a limit marks the account blocked and the next launch picks another.

A CLI driven over stdin (Claude's stream-json, `agy acp`) moves by bringing a new child to the old one's state. `Replay::Keep` host requests (initialize, model, mode, and for ACP the session's opening request, which `reopen` turns into `session/resume`) are sent again with their answers hidden, because the host already has them. `Replay::Pending` requests (an ACP prompt) are sent again as they were, so the host's open request gets its answer from the new account.

## The host sees the pool, in the CLI's own bytes

T3 Code and other hosts parse the CLI's output as the CLI's, so each adapter's `rewrite` changes only the values of usage numbers and reset times to `usage::pool` across the CLI's accounts. `rewrite.rs` finds each value's byte span through `serde_json`'s borrowed `RawValue` and replaces just that span: re-serializing the line would reorder keys, re-escape strings and turn `1` into `1.0`. A reset time inside a message is re-rendered in the CLI's own format, with the UTC offset read back from the CLI's text and the reset it reported, so the wrapper never looks up a time zone. If either cannot be read back, the line stays the CLI's.

## Claude Code moves only its sign-in

Callers bring their own Claude config (a bot's `CLAUDE_CONFIG_DIR` and `--setting-sources`, T3 Code's `~/.claude`), so `claude::point_at_home` leaves `CLAUDE_CONFIG_DIR` alone and sets `CLAUDE_SECURESTORAGE_CONFIG_DIR` to the account home. Claude Code reads only its sign-in from there: the credentials file and, on macOS, the keychain entry name, which it hashes from that path just as it hashed `CLAUDE_CONFIG_DIR`, so accounts signed in before keep working. Transcripts stay in the caller's folder for every account, so a switched session resumes with no shared folder. The variable is undocumented and first ships in 2.1.144; an older CLI ignores it and would run every account on the caller's sign-in, so an added account is refused unless `--version` reports 2.1.144 or newer. Keeping the caller's config also keeps its settings `env` and `apiKeyHelper`, which Claude Code applies over the process environment, so dropping `route_env` names is not enough: settings that point `ANTHROPIC_BASE_URL` at a proxy send the account's sign-in there. An added account's start therefore leads with `--settings` setting each route to `""`, which outranks user, project and local settings. `CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST` looks like the fit but also turns off the stored sign-in. Claude Code does not merge a repeated `--settings`; the last one wins, so every inline JSON object a caller passes gets the empty routes merged in. A `--settings` file is read and its merged copy passed as a file only the user can read in the state folder (`private.rs`), never in argv, where a key would show in the process list. A passthrough that wrote one waits for the CLI instead of exec-ing, so it can remove the copy; meanwhile Ctrl-C, which the terminal already sent to the CLI, only keeps it alive. Each copy stays share-locked while its process lives, so the next run that writes a copy removes any old one nobody holds. Anything else after a `--settings` token is refused: JSON that is not an object, a file it cannot read or that holds no object, which also covers a token that may be another flag's value, since the wrapper does not know Claude Code's option table. A view folder of links does not work instead: Claude Code refuses a symlinked credentials file.

The version floor is the only check at start, because asking Claude Code itself (`claude auth status`) reaches Anthropic even with no real sign-in, and the wrapper cannot cut it off from the network. Instead the [Latest Claude Code](../../.github/workflows/claude-latest.yml) workflow probes the newest release daily with networking cut off: the sign-in and its refresh lock follow the variable, and a pooled start ignores caller settings that redirect the API. On failure it opens an issue naming the version.

## Codex links the caller's config into the account home

Codex reads `auth.json` and hashes its keyring key from `CODEX_HOME`, with no setting that moves only the sign-in, so `CODEX_HOME` must stay the account home. Instead the account home links the entries Codex reads as user config (`codex::CALLER_CONFIG`) to those in `~/.codex`, the folder the shared `sessions/` links to as well. `accounts::prepare` adds any missing link before each start on an added account, so homes made before the links existed are repaired with no new sign-in, and leaves an entry the home already has, except a `skills/` that holds only Codex's bundled `.system` skills. Codex writes `config.toml` through the link. `.env` stays out, because it can set a route `route_env` drops. Codex's state (SQLite databases, `history.jsonl`, `session_index.jsonl`, logs, caches) stays per account. The wrapper only creates links; it opens none of the files.

## Antigravity's home is an undocumented flag, checked on every start

`agy` reads no home variable, so `HomeVia::Custom` lets an adapter point the CLI at a home with arguments. `antigravity::point_at_home` is the one place that does it: the undocumented `--app_data_dir` (relative to `~/.gemini`), plus `DBUS_SESSION_BUS_ADDRESS=disabled:` because `agy` otherwise stores the sign-in in one system keyring entry shared by every folder ([#1610](https://github.com/google-antigravity/antigravity-cli/issues/1610)). An `agy` update could silently ignore the flag and run every account on one sign-in, so before each start on an added account it plants a conversation in a temp folder and asks `agy conversations list` (offline) to list it; if `agy` lists another folder, the start is refused. The probe lives outside every account home, so the wrapper still never looks inside one. macOS and Windows have a keychain no variable disables, so added accounts are refused there. A start that names agy's folders (T3 Code's `agy acp --gemini-dir <profile> --app-data-dir …`) keeps `--gemini-dir`, because `agy` reads the caller's settings and MCP servers there and resolves `--app_data_dir` against it, and loses its `--app-data-dir` to the account's. Nothing is copied out of the caller's folder. When [#155](https://github.com/google-antigravity/antigravity-cli/issues/155) ships a supported override, replace that function's body.

## Picking is pure, state is per file

`rank.rs` orders accounts for a new session and has no I/O: it takes each account's usage, options and recent starts and returns the order. `launch::choose` adds stickiness on top: a session with a fresh binding in `sessions.rs` stays on its account while `rank::can_continue` holds, and only otherwise asks the ranking. Bindings are one file per session id (UUIDs only), written by rename like the usage files, so concurrent wrappers never share a file; `Sessions::census` counts recent starts and live bindings and deletes stale files on every launch. Codex has no session switching, so its launches are ranked but never bound.
