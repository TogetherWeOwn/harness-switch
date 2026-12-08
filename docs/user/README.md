# Harness Switch User Guide

Harness Switch gives AI agents running in T3 Code one entry per AI harness CLI. It starts the real CLI on the subscription account with the most usage left and switches accounts when one hits its limit. Claude Code comes first. It runs on Linux, macOS and Windows.

It does not talk to the network, read your tokens, or touch your requests. It only picks which per-account CLI home folder the official CLI starts with.

## Quickstart

1. [Install](./install.md) the binary.
2. TODO(owner): how to register accounts (their CLI home folders) and how the wrapper learns each account's remaining usage.
3. TODO(owner): how to add the wrapper as an entry where you run your agents.
