---
name: test-harness-switch
description: Verify a change to the wrapper by running it against scratch account folders and a stub CLI. Use after changing account selection, switching, or how the child process is started.
---

# Test harness-switch

1. Build with `cargo build -p harness-switch`.
2. Make a scratch directory with fake per-account CLI home folders (empty placeholders) and a stub program that prints the environment and arguments it receives. Never use your real CLI homes.
3. Write `<scratch>/config.toml` with `[claude]`, `binary = \"<path to the stub>\"` and `homes = [\"<scratch>/a\", \"<scratch>/b\"]`, then run `HARNESS_SWITCH_CONFIG=<scratch>/config.toml HARNESS_SWITCH_STATE_DIR=<scratch>/state harness-switch claude <args>`. The test binary `hs-fake-cli` (built by `cargo build`) is a ready stub; `cargo test` drives it the same way.
4. Check the output: the expected account's home folder reached the stub, the arguments passed through unchanged, and no token or secret appears anywhere.
5. Delete the scratch directory when you are done.

Report the command, the placeholder setup, and the output.
