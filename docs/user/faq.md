# FAQ

## Does Harness Switch read or send my token?

No. It never reads, copies, logs, or passes a token. It only chooses which per-account CLI home folder the official CLI starts with, and the CLI does its own sign-in.

## Does it make network connections?

No. The wrapper opens no sockets and no connections.

## Which CLIs does it support?

Claude Code and Codex. Antigravity, Muse and Devin are planned. Claude Code switches a running session on a limit; Codex picks its account at launch and records usage, with no mid-session switch ([why](../../README.md#harness-switch)).

## What happens when an account hits its limit?

In stream-json mode (T3 Code, the Agent SDK) the session moves to the next account and continues: your tool sees the reply stop and pick up again, in the same session, with no limit message. In other modes the CLI's limit message is shown and the next start uses another account. See [How switching works](../../README.md#how-switching-works).
