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

The wrapper picks a per-account CLI home folder and starts the official harness CLI. It never reads, copies, logs, or passes a token, never touches a request, and opens no sockets, so the CLI keeps all authentication to itself. Two exceptions. On an added Claude Code account it reads a `--settings` file the caller passes, which may hold a key, writes a merged copy only the user can read to the state folder, hands that path to the CLI, and removes it when the launch ends. A wrapper killed outright leaves that copy behind until the next run that writes one removes it, which it does for any copy over a minute old whose lock no running process holds. On an added Codex account it reads the config files Codex will read, which may hold a key, to turn off or refuse a setting that would send the account's sign-in to another address. It opens no other file in an account home, and it prints the names of such settings, never their values. Account folders belong to the user who runs the wrapper and are trusted as theirs. The harness CLI and anything it prints are not trusted to steer the wrapper.

## How to audit and triage

- Name the precondition first: a local user with access to the account folders, a malicious harness CLI output, or a network attacker (the wrapper has no network surface).
- Read tests and comments beside the code before calling a behaviour a defect.
  They show author intent and are evidence, not a decision: a test can pin a
  behaviour nobody chose, and a comment can be stale. Only this file and the
  docs say what is intended. If only a test or comment supports a behaviour,
  report it and say so.
- Follow the claim to its effect. A guard in a caller, a schema, or a version
  check elsewhere often means the cited lines cannot do what the report says.
- Rate severity by what the attacker gains. Reading or leaking a token, rewriting a request, or any outbound connection by the wrapper is critical, because each breaks the hard rule.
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
