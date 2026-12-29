# FAQ

## Does Harness Switch read or send my token?

It never reads the sign-in the CLI saves, sends a request or logs a token. On an added Claude Code account, it reads the optional [`setup-token` file](../../README.md#use-claude-code-without-a-browser). The one-year key from `claude setup-token` takes precedence over a saved sign-in. harness-switch sets `CLAUDE_CODE_OAUTH_TOKEN` for that account's process alone. It never puts the key in an argument or writes it to a file.

Files you pass to Claude Code with `--settings` or `--mcp-config` may hold a key too. On an added account it reads a `--settings` file and hands Claude Code a merged copy. A session that switches accounts gets copies of both kinds of files. Only you can read the copies, and they are removed when the CLI exits. On an added Codex account, the wrapper reads your Codex config and the machine's Codex policy, to find addresses that would get the account's sign-in.

## Does it make network connections?

No. The wrapper opens no sockets and no connections. Only the official CLI talks to its vendor. That includes sign-in checks and usage checks with [`codex app-server`](../../README.md#codex-usage) or `agy usage --json`.

## Which CLIs does it support?

Claude Code, Codex and Antigravity (`agy`). Muse and Devin are planned. Claude Code and Antigravity switch a running session on a limit. The Codex chats of T3 Code move together, once none of them is busy ([how](../../README.md#codex-chats-move-together)). Any other Codex run picks its account at launch and goes back to it for `codex exec resume <id>`.

## How do I add Antigravity accounts?

Run `harness-switch account add antigravity <name>`, sign in with that Google account in the `agy` window that opens, leave it with `/exit`, and check `harness-switch status antigravity`. On macOS and Windows only `agy`'s default account works, because `agy` keeps its sign-in in the system keychain there ([details](../../README.md#antigravity-accounts)).

## How do I stop using an account for a while?

Run `harness-switch account disable <cli> <name>`, and `harness-switch account enable <cli> <name>` to bring it back. No new or resumed session uses it in between, sessions already running there keep going, and its sign-in and settings stay, so there is nothing to sign in again. See [Set up accounts](../../README.md#set-up-accounts).

## What happens when an account is signed out?

New sessions use your other accounts, and `harness-switch status` names the account and the command that signs it in, such as `harness-switch account add claude work`. If the account has a `setup-token` file, replace the key or remove the file to use the saved sign-in. See [When an account needs a sign-in](../../README.md#when-an-account-needs-a-sign-in).

## What happens when an account hits its limit?

In stream-json mode (T3 Code, the Agent SDK) the session moves to the next account and continues: your tool sees the reply stop and pick up again, in the same session, with no limit message. In Antigravity the prompt that hits the limit ends with the limit message, because running it again could repeat what it did. An `agy acp` session is on the next account for your next prompt, and after `agy -p` the next start uses another account. In other modes the CLI's limit message is shown and the next start uses another account. When every account is out, the limit message shows when the first account comes back, not when the last one used does. See [How switching works](../../README.md#how-switching-works).

## Which usage does my tool see?

All of that CLI's accounts together. The usage lines your tool reads (Claude Code's rate-limit events and `get_usage` answers, Codex's rate-limit updates and answers to `account/rateLimits/read`, `agy usage --json`) keep the CLI's exact shape, but each window shows the average use across your accounts and the soonest reset. A window shows 100% only when no account can take work, and its reset is then when the first one can again. To see one account on its own, run `harness-switch status <cli>` or read it from the usage API, where each account is its own entry ([details](../../README.md#what-your-tool-sees)). A `get_usage` answer shows no numbers until a turn on one of your accounts has reported usage.
