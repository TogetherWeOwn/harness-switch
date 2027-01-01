# harness-switch

One entry per AI harness CLI that starts the official CLI on the best subscription account (by default the one whose weekly usage expires soonest) and keeps each session on its account so its prompt cache is reused. For Claude Code and Antigravity it also moves a running session to the next account when one hits its usage limit. The chats of `codex app-server`, which T3 Code uses, [move together once none of them is busy](#codex-chats-move-together). Claude Code, Codex and Antigravity are supported today. Muse and Devin are planned, one adapter each.

| CLI | Entry | Account is chosen | Usage comes from | When the account hits its limit |
| --- | --- | --- | --- | --- |
| Claude Code | `harness-switch claude` | at launch | `rate_limit_event` lines in stream-json output | the session moves to the next account |
| Codex | `harness-switch codex` | at launch | `account/rateLimits/updated` and `account/rateLimits/read` from `codex app-server`, including [checks before a start and for `status`](#codex-usage) | the chats of a `codex app-server` [move together](#codex-chats-move-together) to the next account once none of them is busy; any other run ends, and the next start uses another account |
| Antigravity | `harness-switch antigravity` (or `agy`) | at launch | `agy usage --json`, which harness-switch runs on each account whose record is over 10 minutes old before a launch | an `agy acp` session moves to the next account and the prompt that hit the limit ends; a print run (`-p`) ends, and the next start uses another account |

A Codex session can go on on another account: with Codex 0.179.0, a session resumed on a second ChatGPT account knew its earlier turns, its session file lost and repeated nothing, and its MCP server worked. One `codex app-server` runs many sessions at once, so harness-switch [moves them together](#codex-chats-move-together). It does not move any other running Codex session. Your next `codex exec resume <id>` moves it instead, when its account is out. `codex exec --json` reports a limit but gives no usage numbers.

Antigravity sessions report no quota, so harness-switch asks `agy` itself: `agy usage --json` prints what is left of each account's limits, and harness-switch records it. A paid account has four: a five-hour and a weekly one for the Gemini models, and the same two for the Claude and GPT models. It never asks Google itself; only `agy` does. See [Antigravity accounts](#antigravity-accounts) for how its accounts are kept apart.

Plans differ in the models they have. With two or more accounts, harness-switch asks each Codex and Antigravity account's own CLI which models it has (`model/list` in `codex app-server`, `agy models`), before a start and for `status`, once an hour and after each sign-in. A start on a model then goes to [an account that has it](#how-the-account-is-chosen). For Claude Code it does not ask, because Claude Code lists every model even for an account whose plan has ended.

harness-switch is a process wrapper, not a proxy. The wrapper opens no sockets, never touches a request and never reads the sign-in the CLI saves. It picks which account home folder the official CLI starts with. The CLI signs in, refreshes its login and talks to its vendor by itself. The wrapper reads three kinds of files that may hold a key.

- You can pass files to Claude Code with `--settings` or `--mcp-config`. On an added account, harness-switch reads a `--settings` file to turn off the routes and keys in it, and hands Claude Code a merged copy. For a session that can switch accounts, it also remembers what both kinds of files held at the start, and hands the next account's CLI copies of them. Only you can read the copies. harness-switch removes them when the CLI exits, and never logs what is in them.
- On an added Codex account, harness-switch reads the `config.toml` files Codex will read and the machine's Codex policy, to find addresses that would get the account's sign-in. It copies nothing out of them and never logs their values.
- On an added Claude Code account, harness-switch reads the optional [`setup-token` file](#use-claude-code-without-a-browser) for that account's process alone. It never logs the key or puts it in a file or an argument.

## Install

Download the archive for your platform from the [releases page](https://github.com/TogetherWeOwn/harness-switch/releases), check it against `SHA256SUMS`, and put `harness-switch` on your `PATH`. Builds exist for Linux x86_64, macOS arm64 and Windows x86_64. [Install](./docs/user/install.md) has the details, the build-from-source steps, and how to update without stopping running sessions. `harness-switch --version` prints the installed version. `harness-switch --help` is a short guide to every command, config key and environment variable, and shows where this machine keeps the config, data and state folders. `harness-switch help <command>` (or `<command> --help`) covers one command. `harness-switch claude --help` is still Claude Code's own help.

## Set up accounts

With no setup at all, harness-switch knows one account: the CLI's own default home, found the way the CLI finds it (for Claude Code, `$CLAUDE_CONFIG_DIR`, else `~/.claude`; for Codex, `$CODEX_HOME`, else `~/.codex`; for Antigravity, `~/.gemini/antigravity-cli`).

When it starts a CLI on an account it removes, by name and without reading them, the variables that would send that CLI to another endpoint or credential instead (for Claude Code `ANTHROPIC_BASE_URL`, `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_API_KEY`, `CLAUDE_CODE_OAUTH_TOKEN`, `CLAUDE_CODE_USE_BEDROCK`, `CLAUDE_CODE_USE_VERTEX`, `CLAUDE_CODE_USE_FOUNDRY`, and an inherited `CLAUDE_SECURESTORAGE_CONFIG_DIR`; for Codex `OPENAI_BASE_URL`, `OPENAI_API_KEY`, `CODEX_API_KEY`; for Antigravity `GEMINI_API_KEY`, `AGY_ADC_AUTH`, `CLOUD_CODE_URL`), so the account it picked is the one that runs. On an added Codex account it also removes `CODEX_ACCESS_TOKEN`, `CODEX_AGENT_IDENTITY_AUTHAPI_BASE_URL`, `CODEX_AUTHAPI_BASE_URL`, `CODEX_REFRESH_TOKEN_URL_OVERRIDE` and `CODEX_REVOKE_TOKEN_URL_OVERRIDE`.

A Claude Code account changes only the sign-in. Settings, hooks, plugins, skills, `CLAUDE.md`, MCP servers and session transcripts come from your own config (`$CLAUDE_CONFIG_DIR`, else `~/.claude`), exactly as without harness-switch, so a bot with its own config folder and flags keeps them on every account. On an added account harness-switch sets `CLAUDE_SECURESTORAGE_CONFIG_DIR` to that account's home, where Claude Code 2.1.144 and newer look for the sign-in and nothing else; with an older Claude Code it refuses to start an added account rather than run it on your own sign-in. Your settings can still set those variables and `apiKeyHelper`, which would override the account's sign-in, so on an added account harness-switch also passes `--settings` with each of them empty. Your own `--settings`, inline or a file, gets the same empty values merged in: a file goes to Claude Code as a private merged copy. When the account has a `setup-token` file, the merged settings leave out `CLAUDE_CODE_OAUTH_TOKEN` altogether. Even an empty value would override the key. A value that is not a JSON object, or a file it cannot read, is refused on an added account. Codex reads its sign-in and its config from one home and has no setting that moves only the sign-in, so an added Codex account's home links `config.toml`, `AGENTS.md`, `AGENTS.override.md`, `hooks.json`, `rules/`, `skills/`, `agents/`, `plugins/` and `environments.toml` to those in `~/.codex` (even when `CODEX_HOME` points elsewhere). Each start on an added account links any your `~/.codex` has and the account lacks, so a home made by an older harness-switch is repaired without signing in again. An entry the account already has is kept. `.env` is not linked, since it can set the routes above. Codex's own state (its databases, history and logs) stays per account. On Windows a file link needs Developer Mode; without it harness-switch says so and starts the account without your files.

Your Codex config can send every request, sign-in included, to another address. That stays so on your own account (`~/.codex`, or `CODEX_HOME`). The sign-in of an added account goes only to Codex's own service:

- **Turned off for that start**, with a line on stderr that names each one: `openai_base_url`, a `model_provider` other than `openai`, and `requires_openai_auth` of each entry in `[model_providers]`. harness-switch puts `-c` arguments that do this before yours. Your other settings, MCP servers and `-c` arguments stay.
- **Refused, with an error that names the setting**, because Codex has no value that turns it off: `chatgpt_base_url`, `experimental_realtime_ws_base_url` and `experimental_realtime_webrtc_call_base_url`, whatever address they hold. So is any of these settings in your own `-c` argument, a config file harness-switch cannot read, and Codex's background server (`codex app-server daemon start`, `codex remote-control start`) while there is something to turn off, because it ignores `-c`.
- **Refused under a machine policy** (`/etc/codex/requirements.toml`) that would send the account elsewhere or does not allow Codex's own service: `chatgpt_base_url`, `gateway`, `config_server`, a `model_provider` other than `openai`, `requires_openai_auth` in `[model_providers]`, or `allowed_model_providers` without `openai`. A policy outranks `-c`, and harness-switch does not change it. Your own account still starts under it. A policy about other things, such as sandbox modes or approvals, changes nothing. One harness-switch cannot read is refused.

This covers `config.toml`, the file of a `-p` profile in the account's home and, on Linux and macOS, `/etc/codex`. Not covered:

- An address you add while `codex app-server` runs holds for its next thread, until you restart it.
- An address that your tool sends inside its own requests to `codex app-server` stays, because harness-switch never touches a request.
- A Codex policy that does not come from `/etc/codex`: one set by device management on macOS, the machine-wide settings on Windows, and one that the account's organization keeps in the cloud.

Codex does not let a saved session change its provider. So a session saved on another provider goes on there, but without the added account's sign-in: that provider needs a key of its own, or it turns the request down. This holds for `codex exec resume <id or name>`, `codex resume` and `codex app-server`. A new session that Codex starts from such a resume uses the provider in your config, also without the sign-in. There are two limits:

- `codex exec resume --last` looks only among the sessions on Codex's own service, and starts a new one there when it finds none. Name the session to go on with another one.
- With a `-p` profile that picks a provider, only sessions on Codex's own service resume. For others, leave out `-p` or use your own account.

Add more accounts with the CLI's own login:

```sh
harness-switch account add claude work
harness-switch account add claude personal
harness-switch account add codex work
harness-switch account add antigravity work
harness-switch account list claude
harness-switch account restore antigravity work   # after its provider restored a disabled account
```

`account add` creates a home under the app's data folder (`accounts/<cli>/<name>/`), links one folder of it to the folder the other accounts already share, or for the first account to that folder in the CLI's built-in home (`~/.codex`, `~/.gemini/antigravity-cli`, even when `CODEX_HOME` points elsewhere), so every account sees the same sessions (`sessions/` for Codex, `conversations/` and `brain/` for Antigravity, nothing else; Claude Code needs none, because its sessions stay in your own config), and runs the CLI's own login with that home (`claude auth login`, `codex login`, `agy` with no arguments). Run it again to sign the account in again.

To take an account out of rotation for a while without signing it out:

```sh
harness-switch account disable claude work
harness-switch account enable claude work
```

A disabled account takes no new session, and a session bound to it resumes on another account. Sessions already running there keep going. harness-switch starts nothing on it, usage checks included, until `account enable`. Its home, sign-in and config options stay as they are, so enabling needs no new sign-in, and a usage limit it is under still holds afterwards. Both commands work for every CLI and every account in the pool, `default` included, and repeating either one changes nothing. The choice is kept in the account's state file (`<state folder>/<cli>/<account>.json`), so it survives restarts. `account list` ends a disabled account's line with `disabled`, and `harness-switch status` shows `disabled` as its headroom and in its options. An account its provider disabled is a separate case, shown as `provider-disabled` and undone only by `account restore`: `account enable` never lifts the provider's disable, and `account restore` never lifts yours. When every account of a CLI is disabled, a start fails with an error rather than use one. `cordon = true` in the config is the gentler setting: it keeps new sessions off an account, but sessions bound to it still resume there.

### Prefer an account temporarily

Use a name from `harness-switch account list <cli>`. Each CLI keeps one preference in `<state folder>/<cli>-preference.json`, separate from usage and config.

```sh
harness-switch account prefer claude work
harness-switch account prefer claude personal --until 2030-01-02T15:00:00Z
harness-switch status claude
harness-switch account unprefer claude
```

The second command replaces the first preference. Without `--until`, the choice lasts until you replace or clear it. Use a future RFC 3339 timestamp with a time zone. Expiry takes effect at that second. An invalid command leaves the previous choice intact. Clearing twice is safe.

For new chats, the preference takes precedence over priority, strategy and idle priming. It moves no existing chat: that one returns to the account it last ran on, until it is [forgotten](#forgotten-sessions) after 30 days without activity. A chat that has to leave its account goes by normal selection. To move existing chats off an account, use `account disable`.

The account must be in the pool and able to take the session. A full window that applies to the model rules it out. If another usable account is below the usage or burst threshold that the preferred account reached, or only another one has the model the start names, the wrapper skips the preference. Normal selection and mid-run switching still apply. The preference takes effect again when the account recovers, until expiry.

### Use Claude Code without a browser

On a machine with a browser, run [`claude setup-token`](https://code.claude.com/docs/en/authentication#generate-a-long-lived-token). On the machine that runs harness-switch, put just the one-year key on one line in `setup-token` in the added account's home. For example, create `<data>/accounts/claude/work/` and put the file there, or use a home listed in `[claude].homes`. You can skip `account add`. Run `harness-switch account list claude` to see the homes.

Remove `CLAUDE_CODE_OAUTH_TOKEN` from your user and project settings before using a setup token. harness-switch refuses to launch that account if it finds a conflicting setting or cannot verify those settings.

On Linux and macOS use a regular file only you can read (`chmod 600 setup-token`). harness-switch refuses to start that account if the file is a link, gives anyone else access, is empty or has more than one line. On Windows it cannot check who can read the file and refuses it.

The file takes precedence over a saved sign-in. On each start, harness-switch drops the caller's `CLAUDE_CODE_OAUTH_TOKEN`. If the picked account has the file, harness-switch sets that variable from the file for that process alone. When a session moves, the next account supplies its own key or saved sign-in. The default account ignores the file. If Claude Code refuses the key, replace it or remove the file to use the saved sign-in again.

### When an account needs a sign-in

An account can lose its sign-in: it was signed out, or its provider took the sign-in back. Once its CLI says so, harness-switch leaves the account out of every start and switch while another account can take the session. A running Claude Code session moves to the next account, as at a limit. A Codex or Antigravity session ends with its CLI's own error, and the next start uses another account. harness-switch learns this from sessions with machine-readable output and from the checks below.

Two CLIs can fail in the same words while the account is signed in: `agy` when it has no network, and Codex when a resumed session is on another provider that wants a key. So after such a failure the next start first asks the CLI about that account (`agy usage --json`, whose log names the reason, or `account/read` of `codex app-server`). Failed sessions lead to at most one such check a minute per account. If the check cannot tell, because the network or Google's sign-in service is down, the account stays in use. If its sign-in is lost right after that, starts can keep failing on it for about a minute, until the next check.

`harness-switch status` shows `signed out` as the account's headroom, and below the table the command that signs it in. `account list` ends its line with `signed-out`. After `account add` the account is back at once. If you signed it in with the CLI itself, harness-switch has to find that out: before a start and for `status`, it asks the CLI of each signed-out account, at most every 10 minutes (`claude auth status`, `account/read` of `codex app-server`, `agy usage --json`). The account is back once a check finds it signed in. For Antigravity only a usage reading shows that. While `agy` cannot read the quota, the account stays out, however long that takes, and `account add` brings it back.

The same holds for a Claude or Codex account whose first login never finished, such as an `account add` with its login page still open. If an added account has shown neither a finished login nor a usage reading, the same checks ask its CLI whether it is signed in. If it is not, the account is `signed out` and gets no sessions while another account can take them. When the `account add` finishes its login, the next start can use the account. If that first check cannot tell, the account stays in use and is asked again after 10 minutes. A later login that you give up can also have changed the sign-in, so the next start asks a Codex or Antigravity account again. With a single account there is nothing to choose between, so only `harness-switch status` asks then.

No network, a sign-in service that is down and a 401 that can pass take no account out. When every account is signed out, a start still runs the CLI, so your tool gets its own error.

### Antigravity accounts

`harness-switch account add antigravity work` starts `agy` on the new, empty account. `agy` says it is not signed in and asks for a login method: pick `Google OAuth`. It opens your browser, or prints a Google sign-in link and waits for `authorization code...`; open the link, sign in with that account's Google login, and paste the code the page shows. Then leave `agy` with `/exit` or Ctrl-C twice. harness-switch then runs `agy usage --json` on the new account and says `account work is signed in` when `agy` reports its quota, or that it reports no usage when the sign-in did not finish. It does not check a disabled account. That check runs at the first start after `account enable` or `account restore` puts the account back in use, before the pick. `harness-switch status antigravity` then shows the account's five-hour and weekly use.

`agy` has no documented setting for another home folder yet ([google-antigravity/antigravity-cli#155](https://github.com/google-antigravity/antigravity-cli/issues/155)). Until it does, harness-switch starts `agy` on an added account with its undocumented `--app_data_dir` flag, which puts all of that account's files in its own folder, and turns off the session bus for it (`DBUS_SESSION_BUS_ADDRESS=disabled:`) so `agy` keeps the sign-in in that folder rather than in the system keyring, whose one entry every folder would share. Programs the agent runs inherit that setting, so they cannot reach the desktop session bus; a tool that keeps its login in the system keyring (some `gh` or git credential setups) then cannot read it inside that session. Before it starts `agy` on an added account, harness-switch checks, offline, that this `agy` version still honors the flag, and refuses to start it if not, rather than run two accounts on one sign-in. The default account always runs as plain `agy`.

On macOS and Windows `agy` keeps the sign-in in the system keychain, which no setting turns off, so harness-switch uses only `agy`'s default account there and refuses an added one.

If your accounts already live somewhere else, list their homes in the config file instead. Explicit `homes` replace the default and app-managed accounts; their order breaks ties:

```toml
# Linux: ~/.config/harness-switch/config.toml
# macOS: ~/Library/Application Support/harness-switch/config.toml
# Windows: %APPDATA%\harness-switch\config\config.toml
[claude]
binary = "/usr/local/bin/claude"   # default: `claude` on PATH
homes = ["/srv/claude/a", "/srv/claude/b"]
# default_account = false          # drop the CLI's default home from the pool
```

Codex and Antigravity have the same table, `[codex]` and `[antigravity]`. For sessions to move between Codex or Antigravity accounts, the homes must share one `sessions/` folder (Codex) or `conversations/` and `brain/` folders (Antigravity), a symlink or junction to the same place. `account add` does this for you; for explicit homes, link them yourself.

`HARNESS_SWITCH_CONFIG`, `HARNESS_SWITCH_DATA_DIR` and `HARNESS_SWITCH_STATE_DIR` override the config file, data folder and state folder.

## Use it

Run the CLI through the wrapper: `harness-switch claude <args>`, or call it through a link named `harness-switch-claude`, which behaves the same. Arguments, stdin, stdout, stderr and the exit code pass through.

To give a tool such as T3 Code or an Agent SDK app one Claude entry, point the entry's Claude binary path at `harness-switch-claude` and leave its home folder unset. `harness-switch status claude` shows each account's last known usage and which account the next start will use.

`harness-switch-claude update`, `upgrade`, `--version` and `-v` skip the account pick. So do `update`, `--version` and `-V` for Codex. They run the CLI exactly as you started it, with your own `CLAUDE_CONFIG_DIR` or `CODEX_HOME`. So a tool's version check and its update button act on the real install, and never count as a session start.

T3 Code decides from the binary path how to check and update Claude Code. Only a path that contains `/.local/share/claude/` or `/claude/versions/` counts as the native install, which it compares with the native release and updates with `<binary path> update`. Any other path is compared with the npm package, so a native install behind `harness-switch-claude` shows a false "update available" badge, and its update button would install the npm package. When your `binary` is the native install, give T3 Code a link in a folder whose path contains `/claude/versions/`:

```sh
mkdir -p ~/.local/share/harness-switch/t3/claude/versions
ln -sf ~/.local/bin/harness-switch ~/.local/share/harness-switch/t3/claude/versions/harness-switch-claude
```

and set T3 Code's Claude binary path to that link. Keep the link outside `~/.local/share/claude/`, which Claude Code's installer manages.

The same works for Codex: point the Codex entry's binary path at `harness-switch-codex` (T3 Code starts `codex app-server`, one process for all threads, so all of them are on one account, that of [the first one it opens](#app-server-homes), and [move together](#codex-chats-move-together)).

For Antigravity, link `harness-switch-agy` (`ln -sf ~/.local/bin/harness-switch ~/.local/bin/harness-switch-agy`) and use it where you would run `agy`, including `agy acp`. `--version`, `update`, `changelog`, `help` and `agy acp --login` skip the account pick.

T3 Code accepts only a program named `agy`, so give it a link with that name in a folder of its own and set the Antigravity instance's binary path to it:

```sh
mkdir -p ~/.local/lib/harness-switch/bin
ln -sf ~/.local/bin/harness-switch ~/.local/lib/harness-switch/bin/agy
```

Keep that folder off your `PATH`, or set `binary` under `[antigravity]` to the real `agy`: a link named `agy` that finds itself as `agy` refuses to start. T3 Code runs `agy acp --gemini-dir <profile> --app-data-dir antigravity-acp`. harness-switch keeps `--gemini-dir`, where T3 Code keeps that instance's settings and MCP servers, and puts the picked account in place of `--app-data-dir`, where the sign-in and conversations live. That T3 Code instance needs no sign-in of its own. OpenMausBot does the same and accepts the same link as its Antigravity program path; a link named `antigravity` works too.

## How the account is chosen

**A session returns to the account it last ran on.** Only that account has the session's prompt cache. For Claude Opus 5.6, Sonnet 5.6, Sonnet 5.5, Haiku 5.5 and Fable 5.2 it is also the only one where Claude can use its reasoning from earlier turns: each personal subscription is its own organization, and [the API drops that reasoning in any other](https://platform.claude.com/docs/en/build-with-claude/preserved-thinking#account-bound-thinking). harness-switch remembers which account each session (its `--resume`, `--session-id` or the `session_id` the CLI prints) ran on, in `<state folder>/claude-sessions/<session id>.json`. The next start of that session goes back to the same account, even when another account has more room or a better `priority`, until one of these happens:

- the account is blocked by a limit or a window it counts is 100% used (`reason=account-spent`),
- the start names a model that the account's plan lacks, or that the account [refused](#refused-models), and another account may have it (`reason=account-lacks-model`),
- the account left the config (`reason=account-gone`),
- the account was disabled with `harness-switch account disable`, or by its provider (`reason=account-disabled`),
- the account is past its `ends_at` (`reason=account-ended`),
- the account's sign-in is gone (`reason=account-signed-out`),
- the session was idle for over 30 days and harness-switch has [forgotten](#forgotten-sessions) it (`reason=new`). A shorter pause never moves a session.

Then the session moves to the account that the normal ranking puts first, also when you [prefer](#prefer-an-account-temporarily) another, and the account it moves to is the one it returns to from then on. It does not go back when the old account has room again: that would be a second move, away from the reasoning since the first.

<a id="a-move-counts"></a>**A move counts once the other account has answered.** Until then the session still belongs to its old account and returns there as soon as that has room or is signed in again. So a start that fails elsewhere, such as on an account that is signed out or full, moves nothing, as long as harness-switch can tell that it failed. Below the list are the failures that it takes for an answer. What counts as an answer depends on the start:

- **JSON output** (Claude Code's stream-json, `claude -p` with `--output-format json`, `codex exec --json`, `agy -p` with json or stream-json): the model's answer in the output. What a local command such as `/cost` prints is none. In `agy acp` it is a prompt that ended with a `stopReason` other than `cancelled`, unless [the reply was only an error message](#agy-acp-errors).
- **Any other start**, such as `claude -p` with text output, `codex exec resume` without `--json` or an interactive session: harness-switch cannot see the output, so exit code 0 counts. Another exit code or the end by a signal does not. An interactive session at a terminal also counts once it has run for a minute (time suspended with Ctrl-Z does not count), because closing the terminal ends a good one with an error.

So harness-switch takes these failures for an answer:

- **Three failures of the second kind of start:** a CLI that exits with code 0 without an answer, as `claude -p` with text output does when you cancel it, a limit, sign-in or error screen that you leave with exit code 0, as `/exit` does in Claude Code and `/quit` in Codex, and one that stays open for over a minute.
- **An error that `agy acp` shows in a form harness-switch does not know.** It knows the one that `agy` 1.6.4 uses.

After such a failure the session stays on the new account, even when the old one has room or is signed in again. To bring it back then:

1. Run `harness-switch account disable <cli> <name>` for the account it went to, and for any other account that `harness-switch status <cli>` ranks before the old one.
2. Resume the session once and let it answer. In `agy acp`, load the session and send a prompt.
3. Run `harness-switch account enable <cli> <name>` for each account you disabled.

From then on a start that names the session's id goes to the old account. In `agy acp`, the first chat can return there when your tool loads or resumes it.

<a id="forgotten-sessions"></a>**harness-switch forgets a session 30 days after its last sign of life.** It looks for such sessions at most once a day, when you start that CLI. So it can remember a session for longer than 30 days, but not for less. A forgotten session goes to the account that a new one would get, and returns to that one from then on. In stream-json mode every usage line and every finished turn is a sign of life. A `claude -p` run with only `--output-format stream-json` counts when it starts and when it ends. One with `--output-format json` counts when it ends, and also when it starts if the start names the session's id, as `--resume <id>` does. If it does not name the id, only [verbose output](#verbose-json) shows harness-switch which session it was. An interactive or plain `-p` start hands the terminal to the CLI, so there it is the start itself, or the end of a start that moved the session. A start that does not name its session, such as `--continue`, picks an account as for a new session. So does a program that opens its sessions only once it runs: `agy acp` and `codex app-server`.

Codex sessions follow the same rules when a start names the session's id: `codex exec resume <id>` and `codex resume <id>`. harness-switch learns the id from that start, and from the output of `codex exec --json`, which also counts as a sign of life when it ends. So a session first run without `--json` is remembered from its first resume. A resume by session name or with `--last` is not remembered: the start picks an account as for a new session.

<a id="app-server-homes"></a>With two or more accounts, the chats of a `codex app-server` that your tool talks to over stdin follow these rules too, except a subagent, which goes with its parent. A chat's account is the one whose model last answered in it, so opening a chat, a failed prompt or a move at a limit changes nothing until then. harness-switch learns which chat it is only from your tool's first request to open one (`thread/resume` or `thread/fork`), when an app server already runs on the account for new sessions. If that chat has another account, harness-switch first starts the app server again there. That took under half a second with Codex 0.180.0, and nothing is lost, because no chat is open yet. One app server has one account, so **the first chat decides for all**: a chat of another account that your tool opens after it goes on on the first one's account, and stays there once it got an answer. harness-switch never moves an open chat to bring another one home. An app server whose chats are all closed can change again. If the chat's own account does not start, or your tool did something before that would not come along, the chat opens on the account that is there.

With two or more Antigravity accounts, the first `session/load` or `session/resume` in a fresh `agy acp` process can choose the chat's account. After initialization and any session lists have answered, harness-switch picks as for `agy --conversation <id>`. If the pick changes, it starts `agy acp` again, repeats initialization and sends the original open request. Once the tool has opened a chat or used another operation, affinity keeps using the current process. The usual model and quota switches still apply.

Without a `--model`, a full model-family bucket (`seven_day_sonnet`) does not move a session off its account. If the session does use that family, the CLI's own rejection switches it.

A short throttle or an overloaded error never moves a session: only a spent usage window does. Claude Code retries those by itself.

**The normal ranking applies when no preference takes effect.** Accounts that are blocked, disabled, signed out, cordoned or past their `ends_at` are left out; the rest are ordered by:

1. the models their plan has, as described [below](#models-and-plans);
2. `priority`, lowest first;
3. whether the five-hour (short) window is under `new_session_max_used`, so a long job does not start where it will be forced off minutes later. A running session that harness-switch cannot move to another account stops when any window runs out, so for it the weekly window must be under it too. That is every Antigravity session except `agy acp`, and every Codex one, because even an app server's chats move only once none of them is busy. For these `harness-switch status` shows the ranks. Claude Code always goes by the short window alone. When every account is over it, this step is skipped;
4. storm control: an account that took `storm_starts_per_minute` starts (new, resumed or switched sessions) in the last minute goes behind the others, so a burst of sessions moved off a spent account spreads out instead of landing on one fresh account at once. Starts at the same moment take turns to pick, so each one counts the others. [Only a start with a prompt counts](#what-counts-as-a-start) for longer than a moment;
5. the `strategy`:
   - `drain-soonest` (default) groups accounts by deadline when steps 1 through 4 leave a tie. The deadline is the weekly reset or `ends_at`, whichever comes first. Each group starts with the earliest remaining deadline and includes deadlines less than an hour later. A deadline exactly 3600 seconds later starts the next group. Earlier groups come first, and unknown deadlines come last. Within each group, the account with the most usage left on its tightest window wins.
   - `most-headroom`: the most usage left on the tightest window.
   - `fill-first`: config order.
6. config order.

<a id="models-and-plans"></a>**A start goes where its model is.**

- A start that names a model (`--model`, for Codex also `-m` or `-c model=`) goes only to accounts whose CLI lists it, while one of them has room. This also holds for a resumed session and for an `agy acp` session that moves after a limit. An account whose CLI has not listed its models yet comes next, but a session that last ran there stays unless the account [refused](#refused-models) the model. One that lacks the model is used only when no other account in the pool may have it. When the accounts that have it are out, the start shows their limit message rather than run where the plan lacks the model.
- A start that names no model goes to an account that has every model another account has, even before one with a better `priority`. `codex app-server` and `agy acp` start before your tool can name a model, so a start can land on a plan with fewer models. An account with fewer models is used once the others have no room.
- For a multi-account Codex app server, a single-page `model/list` includes the other eligible accounts’ models and reasoning efforts when they fit the requested page. A temporary limit leaves them in the picker. Hidden models still require `includeHidden`. Codex handles paginated lists and requests that name a provider.
- When the host names a model and effort, the app server can switch before sending the request. If all matching accounts are at their limit, the reply gives the earliest reset. A busy or unsaved chat cannot move safely. Retry when idle or open a new chat with the selection you want.
- When your tool picks a model in `agy acp` that the account's `agy` refuses, and an account that has it has room, the session moves there and your tool gets that account's answer.
- When no account in the pool is known to have the model, the start goes as one without a model, and your tool gets the CLI's own message.

<a id="refused-models"></a>**The start after a refused model goes to another account.** Codex and `agy` can say that the account does not have the model you named. That start ends with the CLI's own message, and harness-switch sends its prompt to no other account. The next start on that model, also one that resumes the session, goes to an account that may have it. The session moves there once that account [has answered](#a-move-counts). Until then its other models still run on the account that refused. From then on all its models run on the new account.

- An overloaded service, a rate limit or a failed request is no refusal, and the session stays. Neither is an error of `agy` that names no available models: `agy` refuses every model while it cannot load its list.
- harness-switch cannot see a refusal in text output or in an interactive session. So before the next start of that session it asks the CLI, which sends no prompt. Codex says how the session's last turn ended, which takes a fraction of a second. That refusal counts even when Codex lists the model for the account. Codex is not asked after a run that is known to have ended well, or when the answer could not change where the session goes, for example because no other account may have the model.
- `agy` can only list its models. harness-switch keeps a list for up to an hour, so when an account loses a model in that time, text and interactive sessions stay on it until the next list.
- A Codex session goes on with its last model when a start names none. After a refusal such a start goes to another account too.
- The refusal no longer counts once the account serves the model (in `agy acp`, once it finishes a prompt on a model that your tool set before that prompt, but not one that [shows only an error](#agy-acp-errors)), after a new sign-in, after `account disable` and `account enable`, or when the CLI lists the account's models anew. Only when the list before had the model as well does it still count. An hour after a refusal, a start on that model uses the account again if no other account has room.

Codex calls its windows `primary` and `secondary`, and the plan decides what each one is: `primary` can be a 5-hour, a 7-day or a 30-day window. harness-switch goes by the length Codex reports with each window. One of a day or less is a short window. Anything longer is a weekly one, whichever name it has. That includes the 30-day window of a free plan, because its unspent usage is lost at its reset in the same way. A reading recorded by an older harness-switch has no length. Until the account's next reading, a `primary` that stood alone and had more than six hours left counts as weekly.

Antigravity's Claude and GPT models have limits of their own, recorded as `five_hour_3p` and `seven_day_3p` after `agy`'s own name for them. A session on such a model goes by those two alone, also for a block, and any other session by the Gemini ones, `five_hour` and `seven_day`. The model is the one your tool last set in `agy acp`, else the start's `--model`. While neither names one, the Gemini limits count. An account that has limits but none for Claude and GPT, as on a smaller plan, does not have those models, so such a session passes it over while another account has them. `agy acp` starts before your tool can name a model. So when your tool then picks one that has no room on the account, and another account has some, the session moves before its next prompt.

When a model has its own weekly bucket (`seven_day_opus`, `seven_day_sonnet`), only a session on that model counts it: the model your tool last set, else its `--model`. On the CLI's own default model, which depends on the account, every such bucket counts. Another model's full bucket does not rule an account out, and when Claude Code reports that only such a bucket ran out, the account stays open to other models. When every open account is blocked or full, a new session uses the one that frees up first, so the CLI shows its own limit message, with that same time. A session that ran before starts on its own account instead, also when that one is signed out, because a start that only shows a limit or asks for a sign-in is no reason to move it. The time in a plain start's message is then that account's, and a resume moves the session as soon as another account has room. An account frees up when its block ends and each full window that limits the model has reset, whichever comes last. A disabled, cordoned or ended account is never that fallback: when no account takes new sessions, nothing starts and harness-switch says so on stderr, naming why for each one. A session already bound to a cordoned account still resumes there.

```toml
[claude]
strategy = "drain-soonest"        # or "most-headroom", "fill-first"
sticky_seconds = 3600             # how long `status` counts a session as active; moves no session
new_session_max_used = 0.95       # 1.0 turns it off
storm_starts_per_minute = 4       # 0 turns it off
prime_idle_windows = true         # false turns priming off

[claude.accounts.work]            # keyed by account name
priority = 1                      # default 0; lower is preferred
ends_at = 2026-12-20              # a cancelled plan's last day (date or date-time, UTC without an offset)
cordon = true                     # no new sessions; sessions already here stay
```

A change to the config, or an account you add, counts from the next start and the next move. So a session that already runs can move to an account you added since, once that is signed in, and stays off one you removed, cordoned or whose `ends_at` has passed. While harness-switch cannot read the file, nothing starts or moves. A `codex app-server` that started with a single account moves only after a restart.

<a id="what-counts-as-a-start"></a>

**A start counts from its first prompt.** Apps also start a CLI only to read usage, models or commands, and close it again. Such a status check takes no place in storm control and primes nothing. Until a start has its first prompt, it counts for at most 15 seconds and only while it runs, so several chats that start at once still spread out before any of them has sent anything. A start that waits longer counts again from its first prompt. The first prompt is:

- for Claude Code with stream-json input, the first user message;
- for a `codex app-server` that its app talks to over stdin, the first `turn/start` or `review/start`, or the first `turn/started` from Codex, which starts the turns of an active goal by itself. Reading a goal, or a change to it that starts no turn, does not count;
- for `agy acp`, the first `session/prompt`. After a switch, a session counts on its new account from its next prompt there;
- for a run with its prompt in the arguments (`claude -p`, `codex exec`, `agy -p`), the start itself. `agy usage --json` has none.

Any other start counts as soon as it starts, because harness-switch does not see its prompts. That is every start that passes straight through, such as the interactive UI, `claude auth status` or `codex login status`, and also `agy` with `--input-format stream-json` and a `codex app-server` that listens on a socket.

**Priming starts an idle short window early.** It applies to Claude Code only. A five-hour window starts counting at an account's first request, not when the last one ended. An account that sits unused keeps its window stopped, so when the ranking finally reaches it, its five hours only begin then. With `prime_idle_windows` on, which is the default, the next new session goes to one idle account instead, so its countdown starts now and its usage comes back sooner. The session stays there like any other; later new sessions follow the strategy again. It repeats after each reset, and only while real sessions start. harness-switch never sends a request of its own. The rules:

- Only a new session primes. A start with `--continue`, `--resume` or `--fork-session` never does.
- Only stream-json sessions and `claude -p` runs with `--output-format json --verbose` prime, because only their output is sure to show that the window started. Verbose output that is only turned on in [Claude Code's settings](#verbose-json) does not count here, because harness-switch does not know of it before the start. A version check, the updater, an interactive start or `-p` with any other output never primes.
- An account is idle when the CLI's own readings say so. It never ran through harness-switch, or its short window reset and no reading came in since. Use outside stream-json sessions sends no reading, so such an account can look idle while its window runs. When Claude Code reports only the weekly window, as it does past the weekly warning, the short window counts as unknown and is not primed.
- Blocked, disabled, signed-out, cordoned and ended accounts, accounts below the top `priority`, and accounts whose weekly window is 90% used or more are never primed.
- Only a session that [gets a prompt](#what-counts-as-a-start) keeps its priming pick. When the CLI ends without one, the pick is free for the next session, logged as `prime-released account=<name> reason=no-prompt`.
- One priming pick per clock minute, and each account at most once an hour, so a burst of new sessions does not all land on idle accounts.

Each pick, stay, priming pick and switch is one line in `<state folder>/claude.log` with the reason, the account's headroom and deadline, and, for a stay, what a new session would have got (`best-new=`). A priming pick reads `prime account=<name> reason=new ... instead-of=<the strategy's pick>`. `harness-switch status` shows each account's rank, deadline, active sessions (seen within `sticky_seconds`) and short-window state, which is `running`, `idle` or `unknown` (as for a Codex account whose plan has no 5-hour window), with the minute of its last priming pick within the hour. It marks the account a new stream-json session would prime.

Above the accounts, `harness-switch status` adds up what is left per window, such as `week: 79% left of 200%, 2 accounts`. Each account that has a reading for the window adds up to 100%. Disabled, signed-out and cordoned accounts and those past their `ends_at` do not count, because no new work goes to them. What an account cannot use counts as gone: the rest of its 5 hours while its week is full, and the rest of its shortest window while it is blocked. An account that reports only a week therefore has 0% of that week left while it is blocked. The text shows whole percents, so a week with 0.3% left reads `0% left`, although the account can still take work. `--json` keeps one decimal, here `0.3`. Antigravity's Claude and GPT limits have lines of their own, such as `week (3p)`. Only accounts that have the limit are in its line, so the 5 hours can read `0% left of 100%, 1 account` while an account without that limit has room. Your tool does not see this total. It still gets [one percentage per window](#what-your-tool-sees).

`harness-switch status [<cli>] --json` prints the same report as JSON. Times are UTC RFC 3339 strings except for `observed_at`. Shares are percent from 0 to 100. A window that nothing has used yet has no reset, so its `resets_at` is `null`. For Antigravity the rank, headroom, deadline and `blocked_until` are those for a Gemini model, and an account also has `blocked_until_3p` while its Claude and GPT models are blocked. Fields may be added. A renamed or removed field raises `version`.

Each account window has an `observed_at` in Unix seconds when the time of its reading is known. The time comes from the start of the observation when available, or from when harness-switch received it. A partial reading leaves the times of carried windows intact. Older cache entries omit the field until that window is observed again. The same field is stored in the account's usage file under `windows.<name>.observed_at`.

Use `harness-switch status codex --refresh-usage <account> --json` to check one eligible Codex account whose cached window is undated, rolled over, or at least 10 minutes old. The check uses the configured Codex CLI's `account/rateLimits/read` request and sends no prompt. This mode skips other accounts' checks and all model lists. Explicit refreshes make at most one attempt per account in a given state directory every 10 minutes, even if Codex gives no reading. Ordinary status uses the age of the account's last reading or check to decide when to ask.

Use `--refresh-usage=<account>` when the account name matches an option.

If either form of `status` is already checking usage for a Codex account, another `status` using the same state directory skips that account's usage check and reports the reading available when it builds the report. Ordinary status continues its other due checks and model lists. Read `observed_at` to tell whether a new sample was recorded.

```json
{
  "version": 1,
  "clis": [{
    "cli": "claude", "binary": "/usr/local/bin/claude", "strategy": "drain-soonest",
    "sticky_seconds": 3600, "new_session_max_used_percent": 95.0, "storm_starts_per_minute": 4,
    "prime_idle_windows": true,
    "preference": {"account": "work", "expires_at": null, "effective": true, "skipped_reason": null},
    "next": {"account": "work", "reason": "preference"},
    "total_left": [{"window": "five_hour", "left_percent": 100.0, "of_percent": 100, "accounts": 1}],
    "accounts": [{
      "account": "work", "rank": 2, "headroom_percent": 80.0,
      "windows": [{"name": "five_hour", "used_percent": 20.0, "resets_at": "2026-12-08T10:00:00Z", "rolled_over": true, "observed_at": 1796720400}],
      "deadline": "2026-12-12T10:00:00Z", "blocked_until": null, "disabled_since": null, "signed_out_since": null, "disabled": false, "sessions": 1,
      "options": {"priority": 0, "cordon": false, "ends_at": null},
      "home": "/srv/claude/work",
      "priming": {"short_window": "idle", "primed_at": null},
      "missing_models": null
    }]
  }]
}
```

When set, `preference` shows the chosen account, its expiry, whether it applies and why it was skipped. An expired preference stays visible until cleared or replaced. The account ranks show the configured order. `next` shows the actual pick for a new session with no model specified, assuming a stream-json start for Claude and ACP for Antigravity. `next.reason` is `preference` when the preference wins. With a preference on file and no account free, `fallback` identifies the account that will show the CLI's own error.

`next.reason` is `rank` for the strategy's own pick. It is `prime` when the next new stream-json Claude session would prime that account; other starts still get the first-ranked account. `rank` is `null` for an account that takes no new session: blocked, disabled, signed out, full, cordoned or ended. `headroom_percent` is `null` while an account is blocked, signed out or disabled, whoever disabled it; its `windows` still show the last reading. `disabled_since` is when the provider disabled the account, and `signed_out_since` when its CLI was first seen without a sign-in; `disabled` is `true` for an account `harness-switch account disable` took out of rotation. `missing_models` lists the models that another account has and this one does not, even when that other account is disabled, signed out, cordoned or ended. A start on one of them passes this account over while an account in rotation may have the model. It is `null` while they are not known, as always for Claude Code. `refused_models` lists the models that the account [refused](#refused-models), and is there only when it refused some. The table says the same in lines below it. When no CLI is named and one CLI's setup fails, its entry is left out of `clis`, the error goes to stderr, and the exit code is not 0.

The numbers come only from the CLI's own output. When Claude Code runs with `--output-format stream-json`, it prints `rate_limit_event` lines with a window's used share and reset time. harness-switch copies those numbers to `<state folder>/claude/<account>.json` and passes the lines on with the numbers of all accounts together ([What your tool sees](#what-your-tool-sees)). <a id="verbose-json"></a>`claude -p` with `--output-format json` and verbose output prints the same events in one JSON array when it ends. `--verbose` turns verbose output on, and so do Claude Code's own settings, such as `"verbose": true` in `.claude.json` or `settings.json`. harness-switch records these events too, but passes that output on unchanged, with the numbers of the one account. It records nothing from the answer to your tool's `get_usage` request because that answer names no account, and Claude Code can give the usage that another account cached in the config folder they share. It never asks a vendor for usage. Each start and switch is logged, without any stream content, to `<state folder>/claude.log`.

<a id="codex-usage"></a>With two or more Codex accounts, harness-switch asks `codex app-server` for usage before a start. It asks each enabled account whose last reading or check is at least 10 minutes old, even if the account is at its limit. `status` does the same even with one account. The check sends `account/rateLimits/read` alongside `account/read` and starts no chat or turn. So if Codex gives an account its usage back early, the next check can put it back in use. With an API key, no network, an older Codex that lacks the request or an answer without windows, harness-switch keeps the last reading.

Your tool can ask `codex app-server` for `account/rateLimits/read` too. Either way, an answer with windows names every one the account has, so it replaces the reading in `<state folder>/codex/<account>.json`. An answer without windows leaves that reading as it is. With or without windows, an answer can also say that the account cannot be used now (`ordinaryUsageAllowed` is `false`, or a limit type is set). That counts as a limit and blocks the account as described below. An `account/rateLimits/updated` notification can leave windows out, so it updates only the ones it names, with their used percent, length and reset time.

At a limit, `codex app-server` sends an `error` notification with `usageLimitExceeded` and `codex exec --json` prints the limit message as an `error` or `turn.failed` line. The limit blocks the account until its window resets. When the line gives no reset time, harness-switch uses the reset of a window it already saw at 100 percent, else one hour, or the end of the block on record if that is later. In both modes harness-switch copies stdout to your tool line for line, with only the usage numbers and reset times changed ([What your tool sees](#what-your-tool-sees)). The interactive UI and `codex exec` without `--json` pass straight through and report no usage.

### Check for early Claude weekly resets

A running Claude Code turn can report that the subscription has weekly room again. Harness Switch lifts the block when its deadline matches the recorded weekly reset. A five-hour reading alone or a turn using extra usage cannot lift it. Other limits and session bindings stay in place.

To recover while no session runs on the account, schedule `harness-switch check-week claude` as the same user, with the same config, data and state folders. For example, this crontab entry checks every 15 minutes. Set the paths to the folders that contain both binaries.

```cron
PATH=/usr/local/bin:/usr/bin:/bin
*/15 * * * * harness-switch check-week claude
```

The command checks each eligible weekly block once. It asks Claude Code for usage in a fresh config folder and sends no prompt. Chat starts and `status` never run this command. Overlapping checks exit without waiting. When Claude Code reports `seven_day_breakdown: null`, the reported reset must put the start of the current seven-day window after the recorded block. A timeout, missing or stale weekly breakdown, enabled extra usage or a change to the account record or configuration leaves the block in place. After saving a recovery, Harness Switch tries to log `weekly-reset` and the account label in `claude.log`. If logging fails, the account stays unblocked.

## How switching works

Switching needs `--input-format stream-json` and `--output-format stream-json`, the mode T3 Code and the Agent SDK use. When the CLI reports that the account hit its usage limit:

1. harness-switch holds the limit messages back from your tool and stops the CLI, once the next start is prepared. An account it cannot prepare a start for, as when the CLI is too old, is skipped, and with none left the session stays where it is.
2. It starts the CLI on the best account this turn has not run on, ranked as for a new session, with `--resume <session id>`. The session is bound to that account once the model has answered there. A later turn starts over, so an account whose limit has lifted can take it again. Within one turn each account is tried once, so a limit that persists never cycles. The session id comes from the CLI's own lines, or from the limit line when the limit comes first. Without a valid one, the session stays and harness-switch says so on stderr. A `--resume-session-at` from the first start is dropped, so the session goes on from its end. The files you named with `--settings` and `--mcp-config` count as they were at the first start, so your tool can remove or replace them once the CLI runs. A pipe, such as a shell's `<(...)`, can be read only once, so a session started with one may not be able to switch.
3. It replays your tool's setup messages (`initialize`, the MCP servers it set, and later model, permission and settings changes) and drops the replies your tool already has. A setup message the old account never answered goes along too, and your tool gets the new account's reply to it. Once the new account has answered them all, harness-switch sends the message `continue` and then passes on what your tool sent meanwhile, except messages that the old CLI may already have ([Check every unanswered message after a switch](#check-every-unanswered-message-after-a-switch)). Nothing runs on the new account if it refuses a message the old one accepted, gives no answer for 60 seconds, or refuses a model change and has no usage left for the model the session then stays on. harness-switch stops the CLI and ends. It says why on stderr, and whether anything that was open may have run. Your tool gets the usage limit, unless the new account has answered what hit it.
4. The answer goes on streaming to your tool in the same session.

Claude Code also switches when it reports a 403 saying that your plan has ended or a payment is past due. Other 403s pass through, also the one for a conversation from another organization. The account is skipped for an hour while another account is available. Only a normal Claude Code session checks whether access is back: after the hour one start tests the account with its first prompt, and the others stay away until it reports usage, for up to two minutes. An app's status check, which [sends no prompt](#what-counts-as-a-start), leaves the test to the next chat. While the account still cannot be used, each wait is twice as long as the last, up to four hours. So after payment it can take that long until the account is picked again.

A `claude -p` run can be that test too, but only with `--output-format stream-json`, or `--output-format json` and [verbose output](#verbose-json), does harness-switch read what it says. With text output, or `json` without verbose output, an answer does not end the wait and a refusal does not lengthen it. A renewed account then gets one start every two minutes until a run that harness-switch reads reports usage.

Antigravity switches when `agy` reports a 403 saying the service "has been disabled in this account for violation of Terms of Service". Other 403s pass through. Unlike a limit, this has no reset: the account is marked disabled in its state file and left out of every start, switch and `agy usage --json` check, across restarts, until you run `harness-switch account restore antigravity <name>` once Google restores its access. harness-switch never checks on its own whether access is back. `harness-switch status` shows the account as `provider-disabled`. When every account is disabled, a start stops with an error instead of starting `agy`.

If no account is left, your tool gets the CLI's own limit message, with the time the first account comes back, and harness-switch says on stderr that no other account can take the session. If the new account's CLI stops before it shows anything, as when it finds no saved conversation to resume, your tool gets the limit message instead and harness-switch names the session on stderr. A request that the new CLI had by then ends with an error that it may have run.

Antigravity never gets the same prompt twice. Every account shares `conversations/` and `brain/`, so a conversation can go on on another account, but nothing in `agy`'s quota message proves that the prompt did nothing before it. In `agy acp` your tool gets the quota message for that prompt, stderr says to check the outcome, and the session moves to the best account not yet tried, where your next prompt runs. In print mode with json or stream-json output (`agy -p <prompt> --output-format stream-json`) the run ends with the quota message, also when it counts no output tokens, and stderr says the same. What you pipe into it reaches `agy` unchanged. harness-switch marks the account blocked, so the next start, such as one with `--conversation <id>`, uses another one. With `--input-format stream-json` it only marks the account blocked. With text output it does not see the limit, so a later start learns of it from `agy usage --json`.

<a id="agy-acp-errors"></a>`agy acp` ends a prompt that failed like one it answered, and the error is only text in the reply. harness-switch reads that text. The quota message counts as the limit. A prompt that brought nothing but an error, such as a missing sign-in or model, does not move the conversation: the next start goes by the account it had before, until an account answers a prompt.

### Codex chats move together

T3 Code runs all Codex chats in one `codex app-server`, and that process has one account. When a chat hits the limit while another account has room, harness-switch waits until no chat has a running turn, an open question or approval, or a background command. Then it ends the app server, starts one on the other account and opens the same chats there. Only then does your app hear of the limit, with a reset that is a few seconds away, so T3 Code goes on by itself.

- harness-switch never ends a turn or a command to move a chat. While a dev server runs in the background of one chat, all chats stay where they are. An active goal, a chat without a first message and a chat your app has just closed hold them back too.
- What your app sends during the change waits and goes to the new app server in order.
- Until your app hears of the limit, it still sees that chat's turn as running, so it sends a message into the chat as `turn/steer`. Codex refuses that message because the turn has ended, and your app has to send it again. T3 Code puts it in its queue.
- Each chat keeps its history, instructions, model, folder, permissions, MCP servers, name and goal. A goal's counters start again, and so do MCP servers that run as a local command.
- After ten minutes of waiting, your app gets the limit with the account's own reset, as it does when you send something to the limited chat before the change. The chats still move once none is busy, but T3 Code goes on by itself only at that reset. Send a message to go on earlier.
- The chats stay on their account when your app did something in that app server that would not come along, such as a sign-in. An account that cannot take the chats is left out, and they go on where they were.
- `<state folder>/codex.log` has a `switch-waits` line for each thing the chats wait for, a `switch-skipped` line when they stay, and a `switch from=` line when they moved. With `chats=0` that is [the change for the first chat](#app-server-homes).

### Check every unanswered message after a switch

When Claude Code changes accounts, any message you sent that has no reply yet may not have run. There are two cases. In both, harness-switch does not send the message to the next account, because the old one may have acted on it.

- **The old CLI had not read the message yet.** On every platform, messages that were already written to the old CLI can be lost when harness-switch stops that CLI. If you sent several, all the unread ones can be lost. Nothing tells you: your tool gets no error, and neither stderr nor the log mentions them.
- **Windows did not confirm the delivery of the last line.** This case concerns only the last message your tool sent to the old CLI. The old account may have run the message, or may never have received it. harness-switch does not send it again by itself. It warns on stderr that "it is not known whether it had the last line from the host" and says to check the outcome before you repeat it. The log, `<state folder>/claude.log`, has a `delivery-unknown` line. The warning does not cover earlier messages, which can still be lost without one.

To avoid a missing or repeated prompt:

- Wait for the reply before you send the next message, so that fewer messages can be waiting unread when the account changes.
- After a switch, check every message that has no reply, not only the last one. Each switch is a `switch from=` line in the log.
- For each of them, first look at the conversation and at what that message asked for, such as changed files. Send that message again only if its work was not done.

## What your tool sees

Your tool talks to harness-switch as it would to the CLI: the same commands, flags, lines and fields. Only the usage numbers and reset times in them describe all of that CLI's accounts together.

- **A usage reading shows the pool.** Each window's use is the average over the accounts harness-switch has a reading for, and its reset is the soonest one that gives usage back. An account whose week is full counts as full in its 5-hour window too, because it cannot use what is left there. That covers Claude Code's `rate_limit_event` lines in stream-json output and its answers to `get_usage`, Codex's `account/rateLimits/updated` notifications and `account/rateLimits/read` answers, and every bucket of `agy usage --json`. Codex windows are averaged by length, so one account's 5-hour `primary` never mixes with another's weekly one. An account with no reading yet does not count in the average, so with one known account your tool sees that account's own numbers. An account with a weekly limit and no 5-hour one counts as unused in the 5 hours, or as full while it has no room. So a 5-hour limit that only an account with a full week has reads about half used beside it, not full. An account with a weekly window and no 30-day reading counts in the 30-day average using its week, or as full if it has no room, including while blocked; an account that reports its own 30-day window contributes that 30-day reading instead. A free plan with only a 30-day window does not count in the weekly average. In every other case an account does not count for a limit it does not have. Blocking removes an account's remaining capacity in its shortest reported general window (including for a weekly-only account), while otherwise keeping its own window readings in the average unless a full window makes them unusable; if every account is out, each account’s shortest general window shows 100%, with the time the first account can take work again (model-specific windows like Opus keep their own reading unless full). Whole percentages shown in `status` can round a small non-zero fraction down to `0%`. Every account that counts for a limit counts the same, also on another plan, because no CLI says how large a plan's limit is. An unused limit counts as 0%. A Claude Code `get_usage` answer shows only the pool, because its own numbers can be another account's. Every window an account has a reading for is in it, also when Claude Code answers without limits. The 5-hour, weekly, Opus and Sonnet windows are `null` without a reading. Extra usage, spend and the splits of a week (`seven_day_breakdown`, `weekly_scoped_shares`) become `null` where Claude Code's answer has them. When it answers with `rate_limits: null`, harness-switch builds the object from the readings alone, so those fields are missing. With no reading either, `rate_limits` stays `null`. Only when your one account is the CLI's own default home does the answer stay Claude Code's.
- **A window shows 100% only when no account can take work.** Its reset is then when the first account can again. While one still can, also one on another plan or with no reading yet, a window shows 99% at most. A model's own week does the same for that model, and Antigravity's Claude and GPT limits for those models.
- **When every account is out, the limit shows the soonest reset.** Claude Code's limit event and its "resets Dec 11, 6am" text, and Codex's "Try again at …" text, name the time the first account comes back, not the reset of the account that ran out last. The time keeps the CLI's own format and time zone. Antigravity's quota message names no time; there `agy usage --json` shows the soonest reset.
- **One account on its own:** `harness-switch status <cli>` lists each account, and in the [usage API](#usage-api) each account is its own entry, so a usage read there is for that account only. `account prefer` requests an account while it is usable. It does not force the CLI to use it.

## Known limits

- The reply that hits the limit is cut off. The next account continues from the saved session after the message `continue`, so the model sees the cut and picks up from there.
- In `agy acp`, a prompt or a new session that ends with the quota message does not run on the next account, because it may have done something first, and `agy` need not show that. Your tool gets the quota message once, stderr says to check the outcome, and the session moves without that prompt. If a prompt or a new session is still open when another request hits the limit, the account keeps running it, your tool gets its reply, and the session moves then. A prompt your tool sends before that still goes to the account that is out. Only a prompt that no account had in full, and setup such as a change of mode, goes to the next account by itself. When every account is out, the session stays, and once one is free again your next prompt still ends with the quota message before the session moves. A turn your tool cancelled, with `$/cancel_request`, `session/cancel` or `session/close`, comes back as cancelled, also when it hit the limit. The latest session of one `agy acp` process moves, and an earlier one with its next prompt. A later start finds a session on the next account only once that has answered a prompt in it. If the CLI there stops before that, your tool gets an error that the request may have run, and the session keeps its account. If the prompt that hit the limit belongs to a session the next account did not open, harness-switch ends with an error, and every session keeps its account. If the next account has a form about a request that is already finished, such as a sign-in, your tool does not see it and the next account gets it back as cancelled.
- A question that the old account still waited for, such as a permission or a form, is withdrawn: with a `control_cancel_request` for Claude Code, with `$/cancel_request` for `agy acp`. An answer your tool sends to it after that goes nowhere, and the next account asks again if it needs to know.
- A turn that your tool stops does not move to another account. This holds for a turn that got an `interrupt`, and from the first signal to end that harness-switch gets, such as SIGTERM. Your tool then sees the limit. After an `interrupt`, its next message can move. An `interrupt` that comes while the next account starts goes there right behind `continue`, and Claude Code ends the turn there.
- Any other request that is open when the session moves, such as `session/list`, gets the answer the old account had written by then, or else an error from harness-switch. The next account does not get it, because the old one may have run it. Such an error says whether the request may have run or no account got it.
- On Windows, harness-switch can stop the old account's CLI before Windows has confirmed that it got the last line your tool sent. The next account does not get that line, because the old one may have acted on it. For a request your tool gets the error that it may have run. For a message, see [Check every unanswered message after a switch](#check-every-unanswered-message-after-a-switch).
- Any other mode (the interactive terminal UI, `claude -p` without `--input-format stream-json`, `agy` with it) picks the account at start only and cannot switch mid-session.
- T3 Code reads some Antigravity files straight from its own profile folder (subagent transcripts, the model a turn ran on). Through harness-switch those files are in the shared account folders, so T3 Code shows none of them, and it shows no Antigravity usage for that instance; `harness-switch status antigravity` and the usage API do.
- Codex switches only in a `codex app-server` that your tool talks to over stdin, and [only once none of its chats is busy](#codex-chats-move-together). In any other mode the turn ends with Codex's own limit message, and the next launch uses another account. Only the account-wide limit blocks an account; a limit on a single model does not.
- A fresh Claude Code account shows no usage until a run with machine-readable output reports it. For Codex and Antigravity, `status` can show usage before the first session.
- A lost sign-in shows in machine-readable output and in the usage checks for Codex and Antigravity. The interactive terminal UI and text output say it to you alone, so harness-switch can go on picking the account until the next check. For Antigravity it is found on Linux and macOS, from what `agy` 1.6.3 writes to its log, because without a network `agy` asks for a sign-in in the same words.
- harness-switch does not read which model `agy` uses by default. When that is a Claude or GPT model and neither the start nor your tool names one, the session is ranked by the Gemini limits, and its quota message blocks those.
- Antigravity's per-account folders rely on `agy`'s undocumented `--app_data_dir` until [#155](https://github.com/google-antigravity/antigravity-cli/issues/155) ships a supported way.
- Most blocks last until the reset time the CLI reported. A [Claude weekly block](#check-for-early-claude-weekly-resets) can lift early. A Codex block ends when an `account/rateLimits/read` answer says that the Codex account can be used and none of its windows resets within 10 minutes of the end of the block, as after an early reset or a change of plan. A block with an hour or less to go stays. Either harness-switch or your tool can ask for that reading.
- The pool is only as fresh as the readings harness-switch has. A Claude Code `get_usage` answer has no numbers until a turn on some account has reported usage, and a model's own week only once a turn has named it. `agy usage` runs on the account with the most limits, so that the pool can show in all of them. A `codex exec --json` limit message keeps Codex's own time, because the reset it names is not known.
- On Linux and macOS, a start without JSON output takes the place of harness-switch. Two kinds run as a child of harness-switch until they end: one that takes a session to another account, and, on an added Claude Code account, every one with a `--settings` file, because harness-switch then removes its merged copy of that file.
- Such a child gets SIGINT, SIGQUIT, SIGTERM, SIGHUP, SIGUSR1, SIGUSR2 and the terminal's stops (SIGTSTP, SIGTTIN, SIGTTOU), whether they go to the whole process group, as with Ctrl-C, or to harness-switch alone, as with `kill <its process ID>` or `timeout --foreground`. To pass on each of them once, harness-switch keeps a small process of its own in the group until the CLI ends. `ps` shows it as `signal-witness`. SIGCONT for harness-switch alone lets the CLI go on after a stop. Any other signal for harness-switch alone does not reach the CLI. The child ignores the signals that your shell or `nohup` has it ignore, as without harness-switch.
- There are three exceptions to that "once". The same signal twice within about 20 ms can arrive once. A second stop for harness-switch alone within a few milliseconds of `fg` can get lost, and then both run on. And without a working `signal-witness`, because it was killed or hangs, SIGINT, SIGQUIT and stops for harness-switch alone do not reach the CLI, and SIGTERM, SIGHUP, SIGUSR1 and SIGUSR2 for the whole group arrive twice.
- Your shell can report `Stopped` while the CLI still runs. That happens after a SIGSTOP for harness-switch alone, which no program can catch, and after a second stop for it alone right after `fg`. On Linux 5.3 or later, `signal-witness` stops the CLI too within about 50 ms. Without a working `signal-witness` the CLI runs on there, and can take the next line that you type at the shell. On macOS the CLI runs on until it reads from the terminal, and then macOS stops it. To avoid all this, stop the whole process group, with Ctrl-Z or `kill -TSTP -- -<process group ID>`. One `fg` brings both back in every case.
- No program can catch SIGKILL either. After one for harness-switch alone, Linux ends such a child too. On macOS the child runs on and can take what you type at the shell. `kill -KILL -- -<process group ID>` ends both.
- Windows: Ctrl-C reaches both harness-switch and the CLI; signal forwarding is Unix-only.
- Claude Code reads auth environment variables before its home folder. harness-switch drops the caller's token before it sets an added account's [own key](#use-claude-code-without-a-browser).

## Remote runs

An orchestrator that starts official CLIs on another machine, such as a GitHub runner, can ask `harness-switch` which account to use and feed the CLI's stdout back into the same local usage, limit, refusal and session state:

```sh
# Dry-run selection without creating a run or start marker
harness-switch run check claude --model opus --allow work=2 --allow personal=1 --json

# Allocate an account and count the run until `run end` or TTL expiry (default 3600s)
harness-switch run start claude job-123 --model opus --session <uuid> --allow work=2 --ttl 1800 --json

# Switch an active run to the next eligible account after feeding its CLI output
harness-switch run next claude job-123 --step 1 --output cli-out.jsonl --allow work=2 --json

# Feed CLI stdout lines (from --output or stdin) into usage, limit and session state
harness-switch run record claude job-123 --output cli-out.jsonl --json

# Release the run's active place (idempotent; never reads stdin unless `--output -` is passed)
harness-switch run end claude job-123 --output cli-out.jsonl --json
```

- **Exit codes:** `0` when an account is picked or recorded, `75` when no eligible account has room (with `reason` and `free_at` in JSON), `2` on invalid arguments or mismatched idempotent parameters, and `1` on runtime or unknown-run errors.
- **Idempotency and concurrency:** `.pick.lock` serializes concurrent picks so two requests never claim the same capped `--allow <account>=<places>` slot. Repeating `run start <cli> <run-id>` with matching `--model` and `--session`, `run next --step <n>`, or `run end` returns the existing outcome without double-counting.
- **TTL expiry:** if a remote runner crashes without calling `run end`, its run stops counting once `expires_at` passes. Ended and expired records remain for 24 hours so late `run record` or `run end` calls still resolve the account.
- The **session home** changes only when the supplied output shows an answer. An empty or whitespace-only file leaves a new session unbound and preserves any earlier answer. If you supply no output for the current account, `run end` assumes the run succeeded.
- **Shared state:** `status --json` reports `active_runs` alongside `sessions` (deduplicated on `(account, session)`), and limits, model refusals, and session bindings recorded by remote runs apply immediately to local starts and vice versa.

## Usage API

`harness-switch-api` is a second binary that serves the usage harness-switch has already recorded over a read-only HTTP API. It follows the management routes of [CLIProxyAPI](https://github.com/router-for-me/CLIProxyAPI) (v8.1.18), so a tool that takes a CLIProxyAPI base URL and management key can list your accounts and their quota without changes. It is not a proxy: it serves no model traffic, makes no outbound connection, and reads only the wrapper's config and its own usage files, never anything inside an account home.

Add an `[api]` table to the config file and start it:

```toml
[api]
management_key_file = "/path/to/key-file"   # a file of yours that holds the key; or management_key = "..."
# listen = "127.0.0.1:8318"                 # loopback only; the default avoids CLIProxyAPI's 8317
# ui_path = "/path/to/management.html"      # the page to serve at /management.html
```

```sh
harness-switch-api                 # flags: --config, --listen, --management-key-file, --ui-path (flags win)
```

`harness-switch-api --help` lists the flags, the `[api]` keys, the served routes and a systemd user unit to run it as a service.

Point the tool at `http://127.0.0.1:8318` with that key (`Authorization: Bearer <key>` or `X-Management-Key`). Without a key, every management route answers an empty 404, as upstream does. The server refuses to start on a non-loopback address, and answers any non-loopback peer `403 remote management disabled`. Keep the key file readable by you only.

**Served (real data), in both `/v0/management` and `/v8/management`:**

- `GET /auth-files` (v8: `/credentials`): one entry per account with `quota.signals` built from the recorded Claude five-hour and seven-day windows (`Anthropic-Ratelimit-Unified-5h-Utilization` and `-Reset`, and the `7d` pair), and for Antigravity `Antigravity-Quota-5h-Remaining-Fraction` and `-Reset`, the `7d` pair, and `3p-5h` and `3p-7d` for its Claude and GPT models. A window that has already reset is left out, and one that nothing has used yet has no `-Reset`. For Antigravity a block is that of the Gemini models. A blocked account shows `unavailable`, `next_retry_after` and a cooldown. An account its provider disabled shows `disabled` and `unavailable`, with no retry time. A signed-out account shows `unavailable`, the status message `signed out` and, in v8, `requires_sign_in: true`. An account taken out with `harness-switch account disable` shows `disabled: true` and `status: "disabled"`. Supports `name`, `auth_index`, `page` and `page_size`.
- `POST /api-call` (v8: `/requests/api-call`) answers a usage read from recorded state and proxies nothing. Send `auth_index` from `auth-files`, `method` `GET` and a `url` whose path ends in `/usage`; the host is ignored and `header` and `data` are never read, so no token is needed. The reply is `{status_code, header, body}` with `body` a JSON string in the usage shape of the account's CLI: Claude `five_hour` and `seven_day` as `{utilization, resets_at}` (percent 0 to 100, RFC 3339), Codex `rate_limit.primary_window` and `secondary_window` as `{used_percent, reset_at}` (unix seconds). A window that has already reset reports `0` and no reset time, and a window never recorded is left out. An unknown `auth_index` is `404`.
- `GET /config` (a minimal tree with no keys), `GET /debug` (v0), `GET /server/server-id` (v8, a stable UUID kept in the state folder), `GET /usage-statistics-enabled`.
- `GET /management.html`, with no key as upstream does, from the file `ui_path` names. It is never downloaded. `GET /healthz`.

**Stubbed (fixed empty answers, because we hold no such data):** `auth-files/models`, `api-key-usage`, `usage-queue` (always `[]`, so nothing is consumed), `api-keys`, `quota/providers`, `latest-version` (a constant, never a lookup), logs and request logs, in-flight requests, `GET /plugins`, model definitions, and the empty provider-key lists.

**Refused, with a JSON error body:**

- `403`: `api-call` for anything but that usage read (other URLs, other methods, a CLI with no usage shape; it would send a token to a vendor), `auth-files/download`, OAuth sign-in, token refresh and verify (`verify` sends a real vendor request), cooldown and quota reset, model refresh, the plugin store, and writes to `usage-statistics-enabled`.
- `405 Allow: GET, HEAD, OPTIONS`: every other write (`PUT`, `PATCH`, `POST`, `DELETE`). The app is read-only.
- `501` on `quota/fetch` (v8: `404` on `plugins/:id/quota`): there is no quota provider, because upstream fills those by calling the vendor.
- `config.yaml` is `404`, and `/v1/*` model paths are `404`.

**Left out, and why:**

- `GET /usage`: upstream removed it in v6.10.0, so a plain `404` matches.
- Redis RESP on the same port: disabled upstream in v8, and a second protocol on the socket.
- The failed-attempt IP ban: on a loopback socket it only locks you out of your own tools. Wrong keys always get `401`.
- Quota signals other than the two recorded windows: the status words and representative claim would be guesses, and the CLI does not output them as data.
- Providers other than Claude: they have no adapter yet, so their `signals` stay `{}`.
- Email and `account` on each entry: knowing them means reading a credential store. `label` is the account name.
- Per-request counters and `recent_requests` history: nothing is proxied, so all twenty buckets are zero (labels are UTC).

The `/management.html` page needs the official management UI file, which you place yourself. The page's Quota tab only gets answers for the usage reads `api-call` can serve from recorded state; its other vendor calls are refused.

## Documentation

- [User guide](./docs/user/README.md)
- [Install](./docs/user/install.md)
- [FAQ](./docs/user/faq.md)

[All docs](./docs/README.md) has the full list.

## Contributing

We have limited review capacity. [CONTRIBUTING.md](./CONTRIBUTING.md) says which pull requests we take. Read it before you report a bug or open a pull request.

- Put feature requests in [Ideas](https://github.com/TogetherWeOwn/harness-switch/discussions/categories/ideas).
- Build from source with the [development runbook](./docs/operations/00_development.md#first-checkout). The [architecture overview](./docs/internals/01_architecture.md) explains how it works.

## License

The source code in this repository is licensed under the [MIT License](./LICENSE).

## Trademarks and forks

The MIT license applies **only to the source code**. It does not grant any rights to TogetherWeOwn's trademarks, branding, or trade dress, including the **Harness Switch** name, wordmark, logos, and application icons.

If you fork, redistribute, or build on Harness Switch's source code:

- **Use your own branding.** Replace the Harness Switch name, wordmark, logos, and application icons in any public fork, redistributed build, website, package, or app store listing.
- **Be explicitly clear that your project is unofficial.** Do not use the Harness Switch name, wordmark, logo, or branding in your own projects without making it unmistakably clear that your project is unofficial and not affiliated with or endorsed by TogetherWeOwn

Using our name, wordmark, logo, or branding in a way that suggests official status or affiliation is trademark infringement and unlawful. **Any project indicating or implying that it is an official version of Harness Switch when it is not will be pursued to the full extent of the law.**

See [TRADEMARK.md](./TRADEMARK.md) for the full trademark and branding policy.
