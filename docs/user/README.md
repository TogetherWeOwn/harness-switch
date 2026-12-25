# Harness Switch User Guide

Harness Switch gives AI agents running in T3 Code one entry per AI harness CLI. It starts the real CLI on the best subscription account, keeps each session on its account for its prompt cache, and moves work to the next account when one hits its limit: a Claude Code or Antigravity session at once, Codex chats [once none of them is busy](../../README.md#codex-chats-move-together). Claude Code, Codex and Antigravity are supported. It runs on Linux, macOS and Windows.

It does not talk to the network, read your tokens, or touch your requests. It only picks which per-account CLI home folder the official CLI starts with. There are two exceptions. The first is the files you pass to Claude Code with `--settings` or `--mcp-config`. On an added account it reads a `--settings` file to turn off the routes and keys in it, and a session that switches accounts gets private copies of both kinds of files. The second is on an added Codex account: it reads your Codex config and the machine's Codex policy, to turn off or refuse addresses that would get the account's sign-in ([details](../../README.md#set-up-accounts)).

## Quickstart

1. [Install](./install.md) the binary.
2. Add accounts with `harness-switch account add claude <name>`, which runs the CLI's own login. The wrapper learns each account's remaining usage from the CLI's own stream-json output. See [Set up accounts](../../README.md#set-up-accounts).
3. Point your agent tool's Claude binary path at `harness-switch-claude` and leave its home folder unset. See [Use it](../../README.md#use-it).
4. Run `harness-switch --help` for every command, config key and environment variable, and where your config, logs and state live.
