# FAQ

## Does Harness Switch read or send my token?

No. It never reads, copies, logs, or passes a token. It only chooses which per-account CLI home folder the official CLI starts with, and the CLI does its own sign-in.

## Does it make network connections?

No. The wrapper opens no sockets and no connections.

## Which CLIs does it support?

Claude Code first. Codex, Antigravity, Muse and Devin are planned.

## What happens when an account hits its limit?

TODO(owner): the switching behavior a user sees, and what happens to a running session.
