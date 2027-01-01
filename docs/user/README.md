# Harness Switch User Guide

Harness Switch gives AI agents running in T3 Code one entry per AI harness CLI. It starts the real CLI on the best subscription account, keeps each session on its account for its prompt cache, and moves work to the next account when one hits its limit: a Claude Code or Antigravity session at once, Codex chats [once none of them is busy](../../README.md#codex-chats-move-together). Claude Code, Codex and Antigravity are supported. It runs on Linux, macOS and Windows.

It opens no network connections and never reads the sign-in the CLI saves. It reads three kinds of files that may hold a key.

- On an added Claude Code account, it reads the optional `setup-token` file. Its key takes precedence over a saved sign-in. Only that account's Claude Code process gets it in `CLAUDE_CODE_OAUTH_TOKEN`.
- It reads a Claude Code `--settings` file to turn off routes and keys on an added account. When a session moves, the next CLI gets private copies of the `--settings` and `--mcp-config` files you passed.
- On an added Codex account, it reads your Codex config and the machine's Codex policy to turn off or refuse addresses that would get the account's sign-in ([details](../../README.md#set-up-accounts)).

## Quickstart

1. [Install](./install.md) the binary.
2. Add accounts with `harness-switch account add claude <name>`, which runs the CLI's own login. On Linux and macOS [without a browser](../../README.md#use-claude-code-without-a-browser), put the one-year key from `claude setup-token` on one line in the account's private `setup-token` file (`chmod 600`). The wrapper learns each account's remaining usage from the CLI's own stream-json output. See [Set up accounts](../../README.md#set-up-accounts).
3. Point your agent tool's Claude binary path at `harness-switch-claude` and leave its home folder unset. See [Use it](../../README.md#use-it).
4. Run `harness-switch --help` for every command, config key and environment variable, and where your config, logs and state live.
