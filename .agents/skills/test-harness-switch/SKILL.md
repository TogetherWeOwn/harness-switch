---
name: test-harness-switch
description: Verify a change to the wrapper by running it against scratch account folders and a stub CLI. Use after changing account selection, switching, or how the child process is started.
---

# Test harness-switch

1. Build with `cargo build -p harness-switch`.
2. Make a scratch directory with fake per-account CLI home folders (empty placeholders) and a stub program that prints the environment and arguments it receives. Never use your real CLI homes.
3. TODO(owner): the exact command line and configuration that point the wrapper at the scratch accounts and the stub.
4. Check the output: the expected account's home folder reached the stub, the arguments passed through unchanged, and no token or secret appears anywhere.
5. Delete the scratch directory when you are done.

Report the command, the placeholder setup, and the output.
