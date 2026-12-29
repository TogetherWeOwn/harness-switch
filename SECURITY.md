# Security

Report vulnerabilities privately through GitHub:
[report a vulnerability](https://github.com/TogetherWeOwn/harness-switch/security/advisories/new). The
[security policy](.github/SECURITY.md) covers disclosure and safe harbor.

The rest of this file is for agents and maintainers auditing Harness Switch or triaging
reports. It defines who is trusted with what, which boundaries a real finding
crosses, and what is intended. The reasoning behind each boundary lives in
[architecture](docs/internals/01_architecture.md),
in their area.

## The model in one paragraph

The wrapper picks a per-account CLI home folder and starts the official harness CLI. It never reads the sign-in the CLI saves, touches a request or opens a socket. It reads three kinds of files that may hold a key. The first is the files a caller names with `--settings` or `--mcp-config` for Claude Code. On an added account the wrapper reads a `--settings` file, writes a merged copy only the user can read to the state folder, and hands that path to the CLI. For a session that can move to another account, it also keeps the bytes of both kinds of files in memory, because the caller can remove the files once the CLI runs. It never logs those bytes or puts them in an argument. When the session moves, it writes them to files with the same protection, and starts the next CLI from those as it started the first one from the caller's files. It looks inside a `--settings` copy only to merge it for an added account, and never inside an `--mcp-config` one. It removes every copy when the launch ends. A wrapper killed outright leaves its copies behind until the next run that writes one removes them, which it does for any copy over a minute old whose lock no running process holds. On Windows a copy has the permissions of the state folder. By default that folder is in your profile. If `HARNESS_SWITCH_STATE_DIR` names another one, make sure only you can read it. The second is the config files Codex will read on an added account. The wrapper reads them to turn off or refuse a setting that would send the account's sign-in to another address, and it prints the names of such settings, never their values. The third is an added Claude Code account's optional `setup-token` file. The wrapper checks that it is a private regular file and sets `CLAUDE_CODE_OAUTH_TOKEN` only in the command for that account. It never writes the key to disk, arguments or logs. Apart from those files and the files a caller names, it opens no file in an account home. Account folders belong to the user who runs the wrapper and are trusted as theirs. The harness CLI and anything it prints are not trusted to steer the wrapper.

## How to audit and triage

- Name the precondition first: a local user with access to the account folders, a malicious harness CLI output, or a network attacker (the wrapper has no network surface).
- Read tests and comments beside the code before calling a behaviour a defect.
  They show author intent and are evidence, not a decision: a test can pin a
  behaviour nobody chose, and a comment can be stale. Only this file and the
  docs say what is intended. If only a test or comment supports a behaviour,
  report it and say so.
- Follow the claim to its effect. A guard in a caller, a schema, or a version
  check elsewhere often means the cited lines cannot do what the report says.
- Rate severity by what the attacker gains. Reading a token outside those exceptions, leaking a token, rewriting a request, or any outbound connection by the wrapper is critical, because each breaks the hard rule.
- Check the reported commit against `main`. Reports often trail fixes.
- Prove a finding with a failing test at the lowest layer that shows it, as
  [Testing](docs/internals/15_testing.md#what-to-test) describes. Do not run a PoC against
  the per-account CLI home folders or any live environment; use a dev server on seeded data.
- Treat report attachments as untrusted. Extract them into an empty directory
  outside the worktree and read PoCs before running anything.
- Fix confirmed findings rather than filing them. Keep advisory details out of
  public PRs until the fix ships.
- When a boundary here changes, update this file and the internal doc that
  explains it in the same PR.
