//! The help pages: `harness-switch --help` and one page per command.
//! `<cli> --help` is never answered here: it passes through to the CLI.

use crate::adapter::{Adapter, HomeVia};
use crate::paths::{CONFIG_ENV, DATA_ENV, Paths, STATE_ENV};

const STATUS: &str = "\
Show each account's last known usage and which account the next start uses.

Usage: harness-switch status [<cli>] [--json]
       harness-switch status codex --refresh-usage <account> [--json]

  <cli>     only this CLI (default: every CLI)
  --json    the same report as JSON (fields may be added; a renamed or
            removed field raises `version`)
  --refresh-usage <account>
            check only this Codex account for stale or undated windows

Above the table is what is left in total per window, 100% for each account that
has a reading and takes new sessions. What an account cannot use counts as gone.
If a preference is set, status shows its expiry and why a start may skip it.
The table lists, per account: its rank for a new session (- when it takes
none: blocked, provider-disabled, signed out, full, disabled, cordoned or
ended), headroom on its tightest window (or blocked, signed out, disabled or
provider-disabled), deadline (weekly reset or ends_at), sessions bound to it,
options (disabled, priority, cordoned, ends), and the short window's state
(running, idle or unknown). Below it is the command that signs in each account
whose sign-in is gone. Starts use the other accounts until then. A line there
also names each Codex or Antigravity account whose plan lacks models that
another account has, also one that takes no new session.
`disabled` is your `account disable`; `provider-disabled` is the provider's.
Claude Code reports usage in stream-json or verbose `-p` json output.
Codex reports usage in `app-server` and limits in `exec --json`.
Before a start and for status, harness-switch asks each account whose last
reading or check is at least 10 minutes old for `account/rateLimits/read`
in `codex app-server` or runs `agy usage --json` for Antigravity.
With only one Codex account, a start asks only to find its sign-in again.
With --refresh-usage, status asks once if the named account can take work
and has an undated, rolled-over or stale window. It skips other accounts'
checks and all model lists. Explicit attempts for the same account and
state directory are at least 10 minutes apart, even without a reading.
Use --refresh-usage=<account> when the account name matches an option.
When either form of status is already checking a Codex account, another
status using the same state directory skips that account's usage check.

Examples:
  harness-switch status
  harness-switch status claude
  harness-switch status codex --json
  harness-switch status antigravity
";

const ACCOUNT: &str = "\
Manage the accounts harness-switch picks from.

Usage:
  harness-switch account add <cli> <name>       add an account, sign it in
  harness-switch account prefer <cli> <name> [--until <RFC3339>]
  harness-switch account unprefer <cli>        clear the preference
  harness-switch account list [<cli>]           list accounts and their homes
  harness-switch account disable <cli> <name>   take it out of rotation
  harness-switch account enable <cli> <name>    put it back in rotation
  harness-switch account restore <cli> <name>   use a provider-disabled one

With no setup, the CLI's own default home is the one account, `default`.
To use homes that already exist, list them in the config file instead:
  [claude]
  homes = [\"/srv/claude/a\", \"/srv/claude/b\"]

An added Claude Code account can use a private `setup-token` file in its
home. Its key takes precedence over a saved sign-in.

See `harness-switch account add --help` and `harness-switch --help`.
";

const ACCOUNT_ADD: &str = "\
Add an account and sign it in with the CLI's own login.

Usage: harness-switch account add <cli> <name>

  <cli>     the CLI: claude, codex or antigravity (agy)
  <name>    up to 64 letters, digits, `.`, `_` and `-`; not starting with
            `.` and not `default`

Creates the home <data>/accounts/<cli>/<name>/ and runs the CLI's login
there (`claude auth login`, `codex login`). For Codex and Antigravity it
first links the session folders (sessions/, conversations/ and brain/) to
the ones every account shares, so a session can resume on any account;
Claude Code keeps sessions in your own config. For Codex it also links your
~/.codex config (config.toml, AGENTS.md, hooks, rules, skills, plugins) into
the home, and every start on the account adds any link it lacks. Run it again
to sign the account in again, as when `status` shows it as signed out.
harness-switch never reads what the login writes.

For Claude Code on Linux or macOS you can skip the login here. Put the
one-year key from `claude setup-token` on one line in the added account's
home, in a regular file named `setup-token` (chmod 600). harness-switch
reads it on each start and sets CLAUDE_CODE_OAUTH_TOKEN for that process
alone. Remove the file to use the saved sign-in again.

Antigravity: `agy` starts with no arguments. Pick Google OAuth, sign in with
that account, then leave with /exit. harness-switch then runs `agy usage
--json` to confirm the sign-in. A disabled account is checked at the first
start after it is back in use. On macOS and Windows `agy` keeps one sign-in in
the system keychain, so only its default account can be used there.

Examples:
  harness-switch account add claude work
  harness-switch account add codex personal
  harness-switch account add antigravity work
";

const ACCOUNT_LIST: &str = "\
List the accounts and their home folders, one per line: <name> <home>,
then, comma-separated, `disabled` for an account `account disable` took out of
rotation, `provider-disabled` for one its provider disabled and `signed-out`
for one whose sign-in is gone.

Usage: harness-switch account list [<cli>]

  <cli>     only this CLI (default: every CLI)

The list is what the next start picks from: the default home (unless
default_account = false), the accounts `account add` made, or the config
file's `homes` when that is set.

Example:
  harness-switch account list claude
";

const ACCOUNT_RESTORE: &str = "\
Pick an account again after its provider restored the access it had disabled.

Usage: harness-switch account restore <cli> <name>

  <cli>     the CLI: claude, codex or antigravity (agy)
  <name>    the account, as `harness-switch account list` names it

When a CLI reports that its provider disabled an account (Antigravity: a 403
for a Terms of Service violation), harness-switch leaves that account out of
every start, every switch and every usage check, across restarts, and `status`
shows it as provider-disabled. It never checks on its own whether access is
back. Run this once the provider tells you the account works again. If it is
still disabled, the next session that runs there reports it and it is left out
again.
It undoes only the provider's disable, never your own `account disable`.

Example:
  harness-switch account restore antigravity work
";

const ACCOUNT_DISABLE: &str = "\
Take an account out of rotation, or put it back.

Usage:
  harness-switch account disable <cli> <name>
  harness-switch account enable <cli> <name>

  <cli>     the CLI: claude, codex or antigravity (agy)
  <name>    an account that `harness-switch account list <cli>` shows

A disabled account takes no new session, and a session bound to it resumes
on another account. Sessions already running there keep going. harness-switch
starts nothing on it, usage checks included, until `account enable`. Its
home, sign-in and config options stay, so enabling needs no new sign-in, and
a usage limit it is under still holds after it. The choice is kept in the
state folder, so it survives restarts, and repeating either command changes
nothing. With no account of a CLI taking new sessions, a start fails with
an error instead of using one. `cordon = true` in the config is the gentler
setting: no new sessions, but sessions bound to the account still resume
there. A provider's disable is separate: `account enable` does not undo it,
and `account restore` does not undo yours.

Examples:
  harness-switch account disable claude work
  harness-switch account enable claude work
";

const ACCOUNT_PREFER: &str = "\
Prefer one account for new sessions.

Usage:
  harness-switch account prefer <cli> <name> [--until <RFC3339>]
  harness-switch account unprefer <cli>

Choose a name from `account list <cli>`. This replaces the CLI's preference
until the given time or, without --until, until you replace or clear it.
Use a timestamp with a time zone, such as 2030-01-02T15:00:00Z.
Clearing a preference twice is safe. Neither command changes the config.

The preference beats priority, strategy and idle priming. Usage and burst
limits still apply. If the account cannot take a session, normal selection
resumes. The preference applies again when the account recovers. See
`status <cli>` for the next pick.

An existing session stays on the account it last ran on, however long it was
idle. `account disable` moves sessions off an account.
";

const RUN: &str = "\
Pick and track accounts for remote runs such as GitHub agents.

Usage:
  harness-switch run check <cli> [options]          dry-run account pick
  harness-switch run start <cli> <run-id> [options] start and count a run
  harness-switch run next <cli> <run-id> [options]  switch account mid-run
  harness-switch run record <cli> <run-id> [opts]   ingest CLI stdout
  harness-switch run end <cli> <run-id> [options]   end a run (idempotent)

Active runs count until `run end` or TTL expiry. Exit 75 means no eligible
account has room right now (with `free_at` in JSON when known).
See `harness-switch run <subcommand> --help` for each command's options.
";

const RUN_CHECK: &str = "\
Dry-run account selection for a remote run without recording a run or start.

Usage:
  harness-switch run check <cli> [--model <model>] [--session <uuid>]
    [--allow <acct>[=<places>]]... [--json]

  <cli>                     claude, codex or antigravity (agy)
  --model <model>           model name (`default` clears it)
  --session <uuid>          conversation UUID for session affinity
  --allow <acct>[=<places>] restrict to listed accounts and optional active cap
  --json                    print machine-readable JSON

Exits 0 when an eligible account is available, 75 when none has room.
";

const RUN_START: &str = "\
Pick an account for a remote run and count it until `run end` or TTL expiry.

Usage:
  harness-switch run start <cli> <run-id> [--model <model>] [--session <uuid>]
    [--allow <acct>[=<places>]]... [--ttl <seconds>] [--json]

  <run-id>                  1..=128 ASCII chars in [A-Za-z0-9._-], no leading .
  --model <model>           model name (`default` clears it)
  --session <uuid>          conversation UUID for session affinity
  --allow <acct>[=<places>] restrict to listed accounts and optional active cap
  --ttl <seconds>           lease time in seconds (1..=86400, default 3600)
  --json                    print machine-readable JSON

Repeating `run start` with an active <run-id> and matching model/session is
idempotent (`reused: true`). Exits 0 on pick, 75 when no account has room.
";

const RUN_NEXT: &str = "\
Switch an active remote run to the next eligible account on the same machine.

Usage:
  harness-switch run next <cli> <run-id> [--step <n>] [--output <path>]
    [--model <model>] [--session <uuid>] [--allow <acct>[=<places>]]...
    [--ttl <seconds>] [--json]

  --step <n>                1-based move number for idempotent retries
  --output <path>           CLI stdout file (or `-` for stdin) to record first
  --model <model>           override model for the next pick
  --session <uuid>          override session UUID
  --allow <acct>[=<places>] restrict to listed accounts and optional active cap
  --ttl <seconds>           refresh lease TTL on switch (1..=86400)
  --json                    print machine-readable JSON

Previously tried accounts are excluded. Exits 0 on switch, 75 when none left.
";

const RUN_RECORD: &str = "\
Feed official CLI stdout lines from a remote run into harness-switch state.

Usage:
  harness-switch run record <cli> <run-id> [--output <path>] [--json]

  --output <path>           CLI stdout file (or `-` / omitted for stdin)
  --json                    print summary JSON

Updates usage, limits, refusals, disabled/signed-out flags and session binding
using the same readers as local observed runs. Works while in 24h retention.
";

const RUN_END: &str = "\
End a remote run so its active place is freed immediately.

Usage:
  harness-switch run end <cli> <run-id> [--output <path>] [--json]

  --output <path>           CLI stdout file (or `-` for stdin) to record first
  --json                    print summary JSON

Never reads stdin unless `--output -` is passed. Safe to call repeatedly.
";

pub const COMMANDS: &[(&str, &str)] = &[
    ("status", STATUS),
    (
        "check-week",
        "Usage: harness-switch check-week claude\n\nCheck blocked Claude weeks once, without sending a prompt.\nSchedule this separately from chat starts.\n",
    ),
    ("run", RUN),
    ("run check", RUN_CHECK),
    ("run start", RUN_START),
    ("run next", RUN_NEXT),
    ("run record", RUN_RECORD),
    ("run end", RUN_END),
    ("account", ACCOUNT),
    ("account add", ACCOUNT_ADD),
    ("account list", ACCOUNT_LIST),
    ("account prefer", ACCOUNT_PREFER),
    ("account unprefer", ACCOUNT_PREFER),
    ("account restore", ACCOUNT_RESTORE),
    ("account disable", ACCOUNT_DISABLE),
    ("account enable", ACCOUNT_DISABLE),
];

/// The page of the longest command that `words` starts with.
pub fn page(words: &[&str]) -> Option<&'static str> {
    COMMANDS
        .iter()
        .filter(|(name, _)| {
            let name: Vec<_> = name.split(' ').collect();
            words.starts_with(&name)
        })
        .max_by_key(|(name, _)| name.len())
        .map(|(_, text)| *text)
}

fn files(paths: Option<&Paths>) -> String {
    let Some(paths) = paths else {
        return String::new();
    };
    format!(
        "
Files on this machine:
  config  {}
  data    {}
  state   {}
",
        paths.config_file.display(),
        paths.data_dir.display(),
        paths.state_dir.display()
    )
}

/// `harness-switch --help`. The CLI list comes from the adapters, so a new adapter shows up by itself.
pub fn main_page(adapters: &[&Adapter], paths: Option<&Paths>) -> String {
    let names: Vec<_> = adapters.iter().map(|adapter| adapter.name).collect();
    let clis: String = adapters
        .iter()
        .map(|a| {
            let name = match a.program {
                program if program == a.name => a.name.to_owned(),
                program => format!("{}, {program}", a.name),
            };
            let home = match a.home {
                HomeVia::Env(variable, _) => format!("home from {variable}"),
                HomeVia::Custom(_) => "account sign-in per start; your settings stay".to_owned(),
            };
            format!("  {name:<20}{home}\n")
        })
        .collect();
    let links: String = adapters
        .iter()
        .map(|adapter| adapter.program)
        .map(|name| {
            if cfg!(windows) {
                format!("  mklink /H harness-switch-{name}.exe harness-switch.exe\n")
            } else {
                format!("  ln -s harness-switch ~/.local/bin/harness-switch-{name}\n")
            }
        })
        .collect();
    let homes = adapters
        .iter()
        .filter_map(|adapter| match adapter.home {
            HomeVia::Env(variable, _) => Some(variable),
            HomeVia::Custom(_) => None,
        })
        .collect::<Vec<_>>()
        .join(", ");
    let files = files(paths);
    let example = names.first().copied().unwrap_or("claude");
    let examples: String = [
        (
            format!("{example} -p \"hello\""),
            "one prompt on the best account",
        ),
        (
            format!("account add {example} work"),
            "add the account `work`",
        ),
        (
            format!("status {example}"),
            "who runs the next start, and why",
        ),
    ]
    .iter()
    .map(|(command, what)| format!("  {:<40}{what}\n", format!("harness-switch {command}")))
    .collect();
    format!(
        "\
harness-switch starts an AI harness CLI on the subscription account with the
most usage left and keeps each session on its account. For a Claude Code
stream-json session it moves the session to the next account when one hits
its limit.
It opens no network connection and never reads the sign-in the CLI saves.
It reads an added Claude Code account's setup-token if present, and the
files you pass to Claude Code with `--settings` or `--mcp-config`, which may
hold a key: an added account gets a private merged copy of the settings, and
a session that moves gets private copies of both. It removes them afterwards.

Usage:
  harness-switch <cli> [args...]          run the CLI on the best account
  harness-switch-<cli> [args...]          the same, through a link
  <cli> [args...]                         the same, through a link named <cli>
  harness-switch status [<cli>] [--json]  usage per account, next pick
  harness-switch check-week claude        check weekly blocks once
  harness-switch run check <cli> [opts]   dry-run a remote account pick
  harness-switch run start <cli> <id>     start and count a remote run
  harness-switch run next <cli> <id>      switch a remote run's account
  harness-switch run record <cli> <id>    record CLI output for a run
  harness-switch run end <cli> <id>       end a remote run
  harness-switch account add <cli> <name> add an account, sign it in
  harness-switch account prefer <cli> <name> [--until <RFC3339>]
  harness-switch account unprefer <cli>        clear the preference
  harness-switch account list [<cli>]     list accounts and their homes
  harness-switch account restore <cli> <name>
                                          pick a disabled account again
  harness-switch account disable <cli> <name>  keep sessions off an account
  harness-switch account enable <cli> <name>   put it back in rotation
  harness-switch help [<command>]         this help, or a command's help
  harness-switch --version                print the version

`<command> --help` shows that command's help. Every argument after <cli>,
--help included, goes to the CLI unchanged: `harness-switch {example} --help`
is the CLI's own help.

CLIs (`harness-switch <cli>` takes either name):
{clis}
Examples:
{examples}
Accounts:
  With no setup, the CLI's default home is the only account, `default`.
  `account add <cli> <name>` adds one under <data>/accounts/<cli>/<name>/.
  Homes that already exist go in the config file as `homes`.
  On Linux and macOS an added Claude Code account can use the one-year key
  from `claude setup-token`. Put it on one line in a regular file named
  `setup-token` in that account's home (chmod 600). The file takes
  precedence over a saved sign-in. The default account ignores it.
  `account disable` leaves an account out until `account enable`; one its
  provider disabled is left out until `account restore`.

Config file (TOML; every key is optional):
  Linux    ~/.config/harness-switch/config.toml
  macOS    ~/Library/Application Support/harness-switch/config.toml
  Windows  %APPDATA%\\harness-switch\\config\\config.toml

  [claude]                     one table per CLI, named after it
  binary = \"claude\"            the CLI to start (default: <cli> on PATH)
  homes = [\"/h/a\", \"/h/b\"]     account homes; replace the default and added
                               accounts, and their order breaks ties
  default_account = true       false leaves the CLI's default home out
  strategy = \"drain-soonest\"   how a new session picks an account:
                                 drain-soonest  start with the earliest weekly
                                                reset or ends_at. Group it with
                                                deadlines less than an hour
                                                later. Prefer the most usage
                                                left in each group. Unknown
                                                deadlines come last.
                                 most-headroom  the most usage left
                                 fill-first     config order
  sticky_seconds = 3600        `status` counts a session as active this
                               long after its last activity; it moves no
                               session: each returns to its account
  new_session_max_used = 0.95  new sessions avoid an account whose 5-hour
                               window is this full (0 to 1; 1 = off); the
                               weekly one too when the session cannot move
                               (Codex, and Antigravity except agy acp)
  storm_starts_per_minute = 4  an account that took this many starts in a
                               minute goes behind the others of its priority
                               for new ones (0 = off); an app's status check,
                               which sends no prompt, is no start
  prime_idle_windows = true    send a new session to an account whose
                               5-hour window is idle, so it starts counting
                               (Claude Code only: stream-json sessions, and
                               -p with json and --verbose)

  [claude.accounts.work]       options for one account, by name
  priority = 0                 lower is preferred
  ends_at = 2026-12-20         the plan's last day (date or date-time; UTC
                               when it has no offset)
  cordon = false               true: no new sessions; current ones stay

  [api]                        read only by harness-switch-api: listen,
                               management_key, management_key_file, ui_path
                               (see `harness-switch-api --help`)

Environment:
  {CONFIG_ENV}       the config file
  {DATA_ENV}     the data folder (added accounts)
  {STATE_ENV}    the state folder (usage, sessions, logs)
  CLAUDE_CONFIG_DIR
      the default Claude Code account's home, and your config on every start
  CLAUDE_CODE_OAUTH_TOKEN
      dropped on each start, then set from the picked account's setup-token
      for that process alone if the account has one
  CLAUDE_SECURESTORAGE_CONFIG_DIR
      set to an added Claude Code account's home: only the sign-in moves;
      `--settings` then turns off routes and keys your settings set, and
      your own `--settings` must be a JSON object, inline or in a file
  {homes}
      the default account's home; each start sets it to the picked
      account's home
  DBUS_SESSION_BUS_ADDRESS
      set to `disabled:` for an added Antigravity account, so `agy` keeps
      that account's sign-in in its own folder
  Each start drops variables that would route the CLI elsewhere. An added
  Codex account also ignores such settings in your Codex config, and does
  not start with one it cannot turn off (chatgpt_base_url) or that the
  machine's Codex policy sets (/etc/codex/requirements.toml).

State and logs (in the state folder):
  <cli>.log                one line per pick, stay and switch, with reason
  <cli>/<account>.json     each account's last usage reading, and whether
                           `account disable` took it out of rotation
  <cli>-preference.json    preferred account and optional expiry
  <cli>-sessions/          which account each session runs on
{files}
T3 Code: set the CLI's binary path to harness-switch-<cli> and leave its
home folder unset. Make the links next to the binary:
{links}With a native Claude Code install, see the README's \"Use it\" section so
T3 Code checks and updates the right install.
T3 Code takes Antigravity only as a program named agy: link
~/.local/lib/harness-switch/bin/agy to harness-switch, in a folder off PATH,
and set it as the binary path. T3 Code's --gemini-dir stays; the picked
account replaces its --app-data-dir.

More: README.md and docs/user/ in
https://github.com/TogetherWeOwn/harness-switch
"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::ADAPTERS;
    use crate::cli::Command;
    use crate::config::{AccountSection, ApiSection, CliSection};
    use crate::rank::Strategy;
    use crate::remote::{RemoteCommand, RemoteRunId};

    fn expected_names<T: serde::de::DeserializeOwned + std::fmt::Debug>(toml: &str) -> Vec<String> {
        let error = toml::from_str::<T>(toml)
            .expect_err("unknown name")
            .to_string();
        let expected = error.split_once("expected").expect("a list").1;
        let names: Vec<_> = expected
            .split('`')
            .skip(1)
            .step_by(2)
            .map(str::to_owned)
            .collect();
        assert!(!names.is_empty(), "{error}");
        names
    }

    fn rendered() -> String {
        let paths = Paths {
            config_file: "/home/user/.config/harness-switch/config.toml".into(),
            data_dir: "/home/user/.local/share/harness-switch".into(),
            state_dir: "/home/user/.local/state/harness-switch".into(),
        };
        main_page(ADAPTERS, Some(&paths))
    }

    #[test]
    fn the_help_names_every_config_key_and_strategy() {
        let help = rendered();
        let mut names = expected_names::<CliSection>("not_a_key = 1");
        names.extend(expected_names::<AccountSection>("not_a_key = 1"));
        names.extend(expected_names::<ApiSection>("not_a_key = 1"));
        #[derive(Debug, serde::Deserialize)]
        #[allow(dead_code)]
        struct Pick {
            strategy: Strategy,
        }
        names.extend(expected_names::<Pick>("strategy = 'not-a-strategy'"));
        for name in names {
            assert!(help.contains(&name), "help does not name `{name}`");
        }
    }

    #[deny(clippy::match_wildcard_for_single_variants)]
    fn usage_line(command: &Command) -> &'static str {
        match command {
            Command::Run { .. } => "harness-switch <cli> [args...]",
            Command::Status { .. } => "harness-switch status [<cli>] [--json]",
            Command::Help(_) => "harness-switch help [<command>]",
            Command::Version => "harness-switch --version",
            Command::CheckClaudeWeek => "harness-switch check-week claude",
            Command::AccountAdd { .. } => "harness-switch account add <cli> <name>",
            Command::AccountPrefer { .. } => {
                "harness-switch account prefer <cli> <name> [--until <RFC3339>]"
            }
            Command::AccountUnprefer { .. } => "harness-switch account unprefer <cli>",
            Command::AccountList { .. } => "harness-switch account list [<cli>]",
            Command::AccountRestore { .. } => "harness-switch account restore <cli> <name>",
            Command::AccountDisable { .. } => "harness-switch account disable <cli> <name>",
            Command::AccountEnable { .. } => "harness-switch account enable <cli> <name>",
            Command::Remote(RemoteCommand::Check { .. }) => "harness-switch run check <cli> [opts]",
            Command::Remote(RemoteCommand::Start { .. }) => "harness-switch run start <cli> <id>",
            Command::Remote(RemoteCommand::Next { .. }) => "harness-switch run next <cli> <id>",
            Command::Remote(RemoteCommand::Record { .. }) => "harness-switch run record <cli> <id>",
            Command::Remote(RemoteCommand::End { .. }) => "harness-switch run end <cli> <id>",
        }
    }

    #[test]
    fn the_help_names_every_command_cli_and_variable() {
        let help = rendered();
        let id = RemoteRunId::parse("job-1").expect("run id");
        let commands = [
            Command::Run {
                cli: String::new(),
                args: Vec::new(),
            },
            Command::Status {
                cli: None,
                json: false,
                refresh_usage: None,
            },
            Command::Help(None),
            Command::Version,
            Command::CheckClaudeWeek,
            Command::AccountAdd {
                cli: String::new(),
                name: String::new(),
            },
            Command::AccountPrefer {
                cli: String::new(),
                name: String::new(),
                expires_at: None,
            },
            Command::AccountUnprefer { cli: String::new() },
            Command::AccountList { cli: None },
            Command::AccountRestore {
                cli: String::new(),
                name: String::new(),
            },
            Command::AccountDisable {
                cli: String::new(),
                name: String::new(),
            },
            Command::AccountEnable {
                cli: String::new(),
                name: String::new(),
            },
            Command::Remote(RemoteCommand::Check {
                cli: String::new(),
                model: None,
                session: None,
                allow: Vec::new(),
                json: false,
            }),
            Command::Remote(RemoteCommand::Start {
                cli: String::new(),
                run_id: id.clone(),
                model: None,
                session: None,
                allow: Vec::new(),
                ttl: 3600,
                json: false,
            }),
            Command::Remote(RemoteCommand::Next {
                cli: String::new(),
                run_id: id.clone(),
                step: None,
                output: None,
                model: None,
                session: None,
                allow: Vec::new(),
                ttl: None,
                json: false,
            }),
            Command::Remote(RemoteCommand::Record {
                cli: String::new(),
                run_id: id.clone(),
                output: None,
                json: false,
            }),
            Command::Remote(RemoteCommand::End {
                cli: String::new(),
                run_id: id,
                output: None,
                json: false,
            }),
        ];
        for command in &commands {
            assert!(help.contains(usage_line(command)), "{command:?}");
        }
        for (command, _) in COMMANDS {
            assert!(
                help.contains(&format!("harness-switch {command}")),
                "{command}"
            );
        }
        for adapter in ADAPTERS {
            assert!(help.contains(adapter.name), "{}", adapter.name);
            assert!(help.contains(&format!("harness-switch-{}", adapter.program)));
            if let HomeVia::Env(variable, _) = adapter.home {
                assert!(help.contains(variable), "{variable}");
            }
        }
        for variable in [CONFIG_ENV, DATA_ENV, STATE_ENV] {
            assert!(help.contains(variable), "{variable}");
        }
    }

    #[test]
    fn every_page_fits_80_columns() {
        let main = main_page(ADAPTERS, None);
        let pages = COMMANDS.iter().map(|(_, text)| *text);
        for text in pages.chain([main.as_str()]) {
            for line in text.lines() {
                assert!(line.chars().count() <= 80, "too wide: {line}");
            }
        }
    }

    #[test]
    fn the_longest_command_wins() {
        assert_eq!(page(&["account", "add", "claude"]), Some(ACCOUNT_ADD));
        assert_eq!(page(&["account"]), Some(ACCOUNT));
        assert_eq!(page(&["status", "claude"]), Some(STATUS));
        assert_eq!(page(&["claude"]), None);
    }
}
