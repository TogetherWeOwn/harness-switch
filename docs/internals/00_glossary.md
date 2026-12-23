# Glossary

- **Harness**: an AI coding CLI that Harness Switch starts, such as Claude Code.
- **Account**: one subscription login of a harness. Each account has its own CLI home folder.
- **CLI home**: the per-account folder the official CLI keeps its own sign-in and state in. Harness Switch picks one and never looks inside it.
- **Wrapper**: the `harness-switch` binary that picks an account and starts the harness CLI.
- **Switch**: starting on another account because the current one hit its limit.
- **May have run**: a CLI got the whole request, or nobody can tell whether it did, and has not answered it, or answered it with a limit. A prompt or a new session that may have run never goes to another account.
- **Question**: a request that a harness CLI sends to the tool that started it, such as a form to fill in or a permission. Only the process that asked gets the answer.
- **Usage API**: the `harness-switch-api` binary. It serves the usage the wrapper recorded, read-only and on loopback, in the shape CLIProxyAPI management clients expect.
- **Binding**: which account a session last ran on. While it is fresh (`sticky_seconds`), the next start of that session uses the same account so its prompt cache is reused.
- **Short window**: a usage window of a day or less, in practice the five-hour one. A new session avoids an account whose short window is nearly full.
- **Weekly window**: a usage window longer than a day: seven days, or the 30 days of a free Codex plan. Codex names its windows by their place, so `rank::kind` tells them apart by the length Codex reports.
- **Status check**: a start that an app makes only to read usage, models or commands. It sends no prompt.
- **Pending start**: a start whose CLI has yet to get its first prompt. It counts for storm control and priming only briefly, and never happened if the CLI ends without a prompt.
- **Deadline**: when an account's unspent weekly usage is lost: its weekly reset, or its `ends_at` when that comes first. The `drain-soonest` strategy starts new sessions on the earliest deadline.
- **Cordon**: an account option that keeps new sessions off an account while sessions already bound to it stay.
- **Disabled account**: an account the user took out of rotation with `account disable`, until `account enable`. Unlike a cordon, sessions bound to it resume elsewhere; sessions already running there keep going. It lives in the account's state file, apart from its usage and any limit, so enabling lifts neither.
- **Provider-disabled account**: an account its provider turned off, such as Antigravity's 403 for a Terms of Service violation. Unlike a blocked account it has no reset: no pick, switch or usage check touches it until the user runs `account restore`. It is a separate flag from the user's own disable, so `account enable` and `account restore` never undo each other.
- **Unpaid account**: a Claude Code account that answered a turn with the 403 for a plan that has ended or a payment that is past due. It is blocked for an hour. Then the first prompt of one start tests it while it stays blocked for the others, and each failed test doubles the wait, up to four hours. A pending start holds the test only for as long as it counts. A turn that reports usage or a limit ends this. A `get_usage` answer does not.
