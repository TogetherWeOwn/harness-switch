---
name: test-harness-switch
description: Verify a change to the wrapper by running it against scratch account folders and a stub CLI. Use after changing account selection, switching, or how the child process is started.
---

# Test harness-switch

1. Run `cargo build -p harness-switch`. It builds `harness-switch` and the stub CLI `hs-fake-cli` into `target/debug`.
2. Make a scratch directory with the empty account folders `a` and `b` and the folders `home`, `state`, `data` and `fake`. Never use your real CLI homes.
3. Write `<scratch>/config.toml`:

	```toml
	[claude]
	binary = "<repo>/target/debug/hs-fake-cli"
	homes = ["<scratch>/a", "<scratch>/b"]
	```

	A stub of your own must answer `--version` with `2.1.144 (Claude Code)` or newer. Otherwise the wrapper refuses every added account.
4. Run the wrapper with an empty environment, so no real sign-in or route reaches it:

	```sh
	env -i PATH=/usr/bin:/bin HOME=<scratch>/home FAKE_DIR=<scratch>/fake \
	  HARNESS_SWITCH_CONFIG=<scratch>/config.toml HARNESS_SWITCH_STATE_DIR=<scratch>/state \
	  HARNESS_SWITCH_DATA_DIR=<scratch>/data target/debug/harness-switch claude -p hi
	```

5. Check the result. The output starts with `acct=<picked account>`. `<scratch>/fake/<account>.args` holds the arguments the CLI received. `<scratch>/state/claude.log` names the account by its label, with no path or token. `harness-switch status claude`, run with the same environment, ranks both accounts.
6. Delete the scratch directory.

Report the command, the placeholder setup, and the output.
