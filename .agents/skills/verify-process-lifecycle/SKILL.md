---
name: verify-process-lifecycle
description: Formally verify child-process ownership, signal forwarding, SIGKILL death binding, and PID-reuse safety in harness-switch with TLC and /statechart. Use after changing proc.rs, observe.rs, supervise.rs, codex/drain.rs, launch.rs, refresh.rs, accounts.rs, app.rs, claude.rs, antigravity.rs, claude/check_week.rs, or clippy.toml.
---

# Verify harness-switch process lifecycle

Check two safety properties across every reachable interleaving of the wrapper, signal forwarder, signal witness, macOS watcher, CLI, caller (including `SIGKILL` at every step and `SIGCHLD = SIG_IGN`), and kernel PID reuse:

1. **`NoForeignSignal`** (`~foreignSignalled`). No actor owned by `harness-switch` sends a signal to a process that `harness-switch` does not own, even when the kernel reuses an ended CLI's PID immediately.
2. **`NoOrphan`** (`(wrapper = "dead" /\ cli = "alive") => (cliPdeathsig \/ WatcherCanStillKill)`). Killing `harness-switch` with `SIGKILL` at any step leaves no CLI process running without a kernel death signal or an armed watcher that will kill it.

A break in `NoForeignSignal` kills an unrelated process on the user's machine. A break in `NoOrphan` leaves a vendor CLI spending usage and running tools after the caller timed out and killed `harness-switch`.

## Coverage record

- **Verification baseline:** [`formal/process-lifecycle/baseline.sha256`](../../../formal/process-lifecycle/baseline.sha256) (SHA-256 fingerprints of all 14 covered files below; survives squash merges, rebase merges, and shallow clones). Refresh it only after confirming that `formal/process-lifecycle/ProcessLifecycle.tla` matches the code.
- **Covered files and symbols:**
  - `crates/harness-switch/src/proc.rs`: `OwnedChild`, `SignalForwarder` (synchronized `ForwardSlot` lock across target lookup, pending-flag consumption, and send), `StandIn`, `StdioConfig`, `ask`, `stdout_within`, `run_status`, `run_in_foreground` (with `OwnedChild::news`, `Witness` and `Pair`), `try_become_cli`, `exec_direct`, `read_exec_error`, `poll_pidfd`, `keep_ended_children`.
  - `crates/harness-switch/src/observe.rs`: `run` (observed CLI startup, forwarding, and `child.wait()`).
  - `crates/harness-switch/src/supervise.rs`: `spawn`, `run`, `Supervisor::pump_stdout`, `Supervisor::switch` (switched CLI startup, stop, switch respawn, and exit).
  - `crates/harness-switch/src/codex/drain.rs`: `Codex::start`, `run`, `Drain::stop`, `Drain::open`, `Drain::end` (one app server after another, each with its own `StandIn`; the old one is reaped before the next one starts).
  - `crates/harness-switch/src/launch.rs`: `run_and_wait`, Windows `run_in_place`.
  - `crates/harness-switch/src/refresh.rs`: `ask`.
  - `crates/harness-switch/src/claude/check_week.rs`: `exchange`.
  - `crates/harness-switch/src/accounts.rs`: `add`.
  - `crates/harness-switch/src/app.rs`: `BECOME` early dispatch to `proc::try_become_cli`.
  - `crates/harness-switch/src/claude.rs` and `crates/harness-switch/src/antigravity.rs`: CLI launch helpers delegating to `proc`.
  - `crates/harness-switch/clippy.toml`, `crates/harness-switch/src/lib.rs`, `crates/harness-switch/src/main.rs`: `#![deny(clippy::disallowed_methods)]` banning raw `Command::{spawn,status,output}`, `Child::{id,kill,wait,try_wait,wait_with_output}`, `nix::sys::signal::{kill,killpg}`, and `rustix::process::{kill_process,kill_process_group}` outside `proc.rs`.

## When to run

Run this check whenever `sha256sum -c formal/process-lifecycle/baseline.sha256` reports a mismatch, or whenever a commit since the last model sync touches any covered file:

```sh
base="$(git log -n 1 --format=%H -- formal/process-lifecycle/baseline.sha256)"
git diff "$base"..HEAD -- crates/harness-switch/src/proc.rs crates/harness-switch/src/observe.rs crates/harness-switch/src/supervise.rs crates/harness-switch/src/codex/drain.rs crates/harness-switch/src/launch.rs crates/harness-switch/src/refresh.rs crates/harness-switch/src/claude/check_week.rs crates/harness-switch/src/accounts.rs crates/harness-switch/src/app.rs crates/harness-switch/src/claude.rs crates/harness-switch/src/antigravity.rs crates/harness-switch/src/lib.rs crates/harness-switch/src/main.rs crates/harness-switch/clippy.toml
```

Also run it before changing how child processes are spawned, signalled, or reaped.

## Run the check

1. Run the compiler and linter boundary check so no raw PID or bare `Child` escaped `proc.rs`:

	```sh
	cargo clippy --locked --all-targets --all-features -- -D warnings
	```

2. Run the exhaustive TLA+ suite across all five past bug regressions (`#57`, `#96`, `#103`, `#105`, `#106`), historical `main`/PR `#108` gaps, and current Linux, macOS, and Windows configs:

	```sh
	bash formal/process-lifecycle/check.sh
	```

	Set `TLA2TOOLS=/path/to/tla2tools.jar` if `tla2tools.jar` is not in `~/.cache/` or on `PATH`.

3. Read every spec result or counterexample with the `/statechart` skill against `formal/process-lifecycle/ProcessLifecycle.tla`, the target `.cfg` under `formal/process-lifecycle/configs/`, and the plain-English view `formal/process-lifecycle/view.mjs`. `/statechart` draws the state graph when a config passes and prints the shortest path in plain English when an invariant breaks.

4. Run the real-process stress and ownership tests:

	```sh
	cargo test --locked -p harness-switch --test process_ownership
	```

## Expected platform results

- **Linux (`linux-observed`, `linux-switched`, `linux-check`, `linux-foreground`):** `NoForeignSignal`, `NoOrphan`, and TLC's built-in deadlock check hold across all reachable states, including `SIGCHLD = SIG_IGN`, `waitid` failure, `pidfd_open` fallback (`ENOSYS`/`EMFILE`/`ENFILE`), grandchildren holding stdout, and an account switch.
  - `run_in_foreground` keeps a second process, the signal witness, that also stops and continues the CLI. `linux-foreground` covers it. Two configs reap the CLI before that process has ended, and both have to break `NoWitnessForeignSignal`: `bug-witness-reap-before-end` at the CLI's end, and `bug-witness-stop-news-reaps` when the CLI ends between the look that sees a stop and the wait that takes it. `pidfd_open` always works in these two, so no other process of ours can signal a foreign one and hide that the witness did not. `linux-foreground` has the fallback.
- **macOS (`macos-observed-wrapper`, `macos-observed-follow`, `macos-observed-full`, `macos-switched`, `macos-moved`):**
  - `NoWrapperForeignSignal`, `NoReapWhileWatcherArmed`, and TLC's deadlock check hold across all reachable states: the single-owner lock prevents the wrapper itself from signalling a reused PID, and the watcher always lets go before reaping.
  - `WatcherDisarmsDespiteGrandchild` holds under `LiveSpec` (`macos-observed-follow`) whenever `kevent` succeeds, so a grandchild holding stdout cannot pin the watcher open after the CLI exits.
  - Because macOS has neither `PR_SET_PDEATHSIG` nor `pidfd`, observed runs with the `/bin/sh` watcher have two unavoidable platform counterexamples: `NoForeignSignal` breaks if the wrapper receives `SIGKILL` and `launchd` reaps the CLI with PID reuse before the watcher runs `kill -9`, and `NoOrphan` breaks if `kevent` fails for three seconds and `follow` disarms early. Switched runs without a watcher keep `NoForeignSignal` clean and break `NoOrphan` in 2 steps on wrapper `SIGKILL`.
  - `codex/drain.rs` gives each app server a watcher of its own (`macos-moved`): `NoWrapperForeignSignal`, `NoReapWhileWatcherArmed` and `NoOrphan` hold across a change of accounts as long as `kevent` succeeds.
- **Windows (`windows-observed`, `windows-switched`):** `NoForeignSignal` and TLC's deadlock check hold across all reachable states (Win32 kernel process handles, no POSIX signal forwarding). `NoOrphan` breaks in 2 steps on wrapper termination because Windows has no parent-death signal without a Job Object.

## Telling a real bug from a modeling error

1. When TLC finds a new invariant violation, open the shortest path with `/statechart` and replay each step one action at a time against the real Rust code in `crates/harness-switch/src/proc.rs` and its callers.
2. Check whether every transition in the counterexample matches an actual indivisible step in the Rust code.
   - If the real code can take those steps, it is a real bug. Write a reproducing test in `crates/harness-switch/tests/process_ownership.rs` before fixing it, and never weaken `NoForeignSignal` or `NoOrphan`.
   - If a step in the trace is impossible in the real code (for example, an action omitted a guard that the real code enforces), tighten that single action in `ProcessLifecycle.tla`, confirm that all eight `bug-*` regression configs still fail on their exact invariants, and re-run `check.sh`.

## Updating the verification

When you intentionally change child-process handling:

1. Update `ProcessLifecycle.tla` and the relevant `.cfg` files so every indivisible step still matches the code 1:1.
2. Confirm `bash formal/process-lifecycle/check.sh` passes (all eight `bug-*` configs still fail on their expected bugs, and all four `linux-*` configs plus `macos-observed-wrapper`, `macos-observed-follow` and `macos-moved` pass).
3. Refresh `formal/process-lifecycle/baseline.sha256` with `sha256sum` over the 14 covered files only after confirming that the model matches the code, and verify `sha256sum -c formal/process-lifecycle/baseline.sha256` succeeds.

## Bounds and assumptions

- Models one numeric PID slot with arbitrary reuse (`free -> cli -> free -> foreign`) and up to one account switch (`switchesLeft = 1`) in `switched` mode.
- Linux `NoOrphan` assumes the vendor CLI binary does not carry set-user-ID, set-group-ID, or file capabilities (the Linux kernel clears `PR_SET_PDEATHSIG` on exec of privileged binaries) and that the thread that spawned the child stays alive until the child finishes (true for every caller in `harness-switch`).
- Does not model processes spawned by the CLI outliving a killed CLI: by design, `harness-switch` kills only the CLI's own process, never its grandchildren.
