# harness-switch

One entry per AI harness CLI that starts the official CLI on the subscription account with the most usage left, and moves a running session to the next account when one hits its usage limit. Claude Code is supported today. Codex, Antigravity, Muse and Devin are planned, one adapter each.

harness-switch is a process wrapper, not a proxy. It never reads, copies, logs or passes a token, never touches a request, and opens no sockets. It only picks which account home folder the official CLI starts with. The CLI signs in, refreshes its login and talks to its vendor by itself.

## Install

Download the archive for your platform from the [releases page](https://github.com/TogetherWeOwn/harness-switch/releases), check it against `SHA256SUMS`, and put `harness-switch` on your `PATH`. Builds exist for Linux x86_64, macOS arm64 and Windows x86_64. [Install](./docs/user/install.md) has the details and the build-from-source steps.

## Set up accounts

With no setup at all, harness-switch knows one account: the CLI's own default home, found the way the CLI finds it (for Claude Code, `$CLAUDE_CONFIG_DIR`, else `~/.claude`).

Add more accounts with the CLI's own login:

```sh
harness-switch account add claude work
harness-switch account add claude personal
harness-switch account list claude
```

`account add` creates a home under the app's data folder (`accounts/claude/<name>/`), links its `projects/` folder to the default home's `projects/` so every account sees the same sessions, and runs `claude auth login` with that home. Run it again to sign the account in again.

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

For sessions to move between accounts, the homes must share one `projects/` folder (a symlink or junction to the same place). `account add` does this for you; for explicit homes, link them yourself.

`HARNESS_SWITCH_CONFIG`, `HARNESS_SWITCH_DATA_DIR` and `HARNESS_SWITCH_STATE_DIR` override the config file, data folder and state folder.

## Use it

Run the CLI through the wrapper: `harness-switch claude <args>`, or call it through a link named `harness-switch-claude`, which behaves the same. Arguments, stdin, stdout, stderr and the exit code pass through.

To give a tool such as T3 Code or an Agent SDK app one Claude entry, point the entry's Claude binary path at `harness-switch-claude` and leave its home folder unset. `harness-switch status claude` shows each account's last known usage and which account the next start will use.

## How the account is chosen

At every start harness-switch reads its own per-account usage files and picks the account with the most headroom: 1 minus the highest used share of its windows (Claude: five-hour and seven-day). A window whose reset time has passed counts as empty. An account blocked by a limit is skipped until its reset time. An account with no data yet counts as unused, so it gets tried and learns its numbers. Ties go to the earlier account.

The numbers come only from the CLI's own output. When Claude Code runs with `--output-format stream-json`, it prints `rate_limit_event` lines with each window's used share and reset time. harness-switch copies those numbers to `<state folder>/claude/<account>.json` and passes the lines on unchanged. It never asks a vendor for usage. Each start and switch is logged, without any stream content, to `<state folder>/claude.log`.

## How switching works

Switching needs `--input-format stream-json` and `--output-format stream-json`, the mode T3 Code and the Agent SDK use. When the CLI reports that the account hit its usage limit:

1. harness-switch holds the limit messages back from your tool and stops the CLI.
2. It starts the CLI on the account with the most headroom left, with `--resume <session id>`.
3. It replays your tool's setup messages (`initialize` and later model or permission changes), drops the duplicate replies, and sends the message `continue`.
4. The answer streams to your tool as if nothing happened, in the same session.

If no account is left, your tool gets the CLI's own limit message unchanged.

## Known limits

- The reply that hits the limit is cut off. The next account continues from the saved session after the message `continue`, so the model sees the cut and picks up from there.
- Any other mode (the interactive terminal UI, `-p` with text output) picks the account at start only and cannot switch mid-session.
- Usage is known only for accounts that have run through harness-switch in stream-json mode. A fresh account shows no data until its first run.
- An account blocked by a limit stays skipped until the reset time the CLI reported, even if the limit lifts earlier.
- Windows: Ctrl-C reaches both harness-switch and the CLI; signal forwarding is Unix-only.
- Claude Code reads auth environment variables before its home folder, so a token in the environment overrides the account harness-switch picked.

## Documentation



- [User guide](./docs/user/README.md)
- [Install](./docs/user/install.md)
- [FAQ](./docs/user/faq.md)

[All docs](./docs/README.md) has the full list.

## Contributing

We have limited review capacity. Small, focused fixes are the most likely to be merged. Features need an approved discussion first.

- Read [CONTRIBUTING.md](./CONTRIBUTING.md) before you report a bug or open a pull request.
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
