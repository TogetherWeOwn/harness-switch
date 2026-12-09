# FAQ

## Does Harness Switch read or send my token?

No. It never reads, copies, logs, or passes a token. It only chooses which per-account CLI home folder the official CLI starts with, and the CLI does its own sign-in.

## Does it make network connections?

No. The wrapper opens no sockets and no connections. Only the official CLI talks to its vendor, including when harness-switch runs `agy usage --json` to learn an Antigravity account's quota.

## Which CLIs does it support?

Claude Code, Codex and Antigravity (`agy`). Muse and Devin are planned. Claude Code switches a running session on a limit; Codex and Antigravity pick their account at launch and record usage, with no mid-session switch ([why](../../README.md#harness-switch)).

## How do I add Antigravity accounts?

Run `harness-switch account add antigravity <name>`, sign in with that Google account in the `agy` window that opens, leave it with `/exit`, and check `harness-switch status antigravity`. On macOS and Windows only `agy`'s default account works, because `agy` keeps its sign-in in the system keychain there ([details](../../README.md#antigravity-accounts)).

## What happens when an account hits its limit?

In stream-json mode (T3 Code, the Agent SDK) the session moves to the next account and continues: your tool sees the reply stop and pick up again, in the same session, with no limit message. In other modes the CLI's limit message is shown and the next start uses another account. When every account is out, the limit message shows when the first account comes back, not when the last one used does. See [How switching works](../../README.md#how-switching-works).

## Which usage does my tool see?

All of that CLI's accounts together. The usage lines your tool reads (Claude Code's rate-limit events, Codex's rate-limit updates, `agy usage --json`) keep the CLI's exact shape, but each window shows the average use across your accounts and the soonest reset. To see one account on its own, run `harness-switch status <cli>` or read it from the usage API, where each account is its own entry ([details](../../README.md#what-your-tool-sees)).
