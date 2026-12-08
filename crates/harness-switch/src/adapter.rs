use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::usage::UsageUpdate;
use crate::{claude, codex};

/// What one stdout line of a supervised CLI means to the switcher.
#[derive(Debug, Clone, PartialEq)]
pub enum Signal {
    Pass,
    Usage(UsageUpdate),
    Rejected(UsageUpdate),
    LimitReached {
        resets_at: Option<i64>,
    },
    SessionId(String),
    ReplayResponse(String),
    /// A turn finished: the session is active, so its account binding stays fresh.
    TurnEnd,
}

/// Whether a stdin line must be replayed to a new child after a switch.
/// Only the latest line per `slot` is kept, in first-seen order.
#[derive(Debug, Clone, PartialEq)]
pub enum Replay {
    Keep {
        slot: &'static str,
        request_id: String,
    },
    No,
}

/// What a CLI needs to provide for harness-switch to move a running session to another account.
pub struct Switching {
    pub session_id_arg: fn(&[OsString]) -> Option<String>,
    /// Whether a start continues an earlier conversation, with or without naming its session id.
    pub continues: fn(&[OsString]) -> bool,
    pub resume_args: fn(&[OsString], &str) -> Vec<OsString>,
    pub continue_line: fn(&str) -> Vec<u8>,
    pub replay: fn(&[u8]) -> Replay,
}

/// Everything that differs between vendor CLIs. One static entry per CLI.
pub struct Adapter {
    pub name: &'static str,
    pub home_env: &'static str,
    /// Variables that send the CLI to another endpoint or credential instead of the account's own
    /// sign-in. Removed by name at launch, never read, so the picked account is the one that runs.
    pub route_env: &'static [&'static str],
    pub default_home: fn() -> Option<PathBuf>,
    /// Directories inside an account home that every account shares, so a session can resume on another account.
    pub shared_dirs: &'static [&'static str],
    pub login_args: &'static [&'static str],
    /// Invocations that use no account, such as the version or the updater. They run as the bare CLI would.
    pub account_free: fn(&[OsString]) -> bool,
    /// Whether this invocation's stdout is a JSON-lines stream that `classify` can read.
    pub supervise: fn(&[OsString]) -> bool,
    pub classify: fn(&[u8]) -> Signal,
    /// `None` means the CLI only picks its account at launch: its stream is observed, never switched.
    pub switching: Option<Switching>,
}

impl Adapter {
    /// Points `command` at `home` and drops inherited route overrides.
    pub fn on_account<'c>(&self, command: &'c mut Command, home: &Path) -> &'c mut Command {
        for name in self.route_env {
            command.env_remove(name);
        }
        command.env(self.home_env, home)
    }
}

/// The model a launch asks for (`--model x`, `--model=x` or `-m x`), used to rank by that model's own bucket.
pub fn model_arg(args: &[OsString]) -> Option<String> {
    let mut iter = args.iter().filter_map(|arg| arg.to_str());
    while let Some(arg) = iter.next() {
        if arg == "--model" || arg == "-m" {
            return iter.next().map(str::to_owned);
        }
        if let Some(value) = arg.strip_prefix("--model=") {
            return Some(value.to_owned());
        }
    }
    None
}

pub static ADAPTERS: &[&Adapter] = &[&claude::ADAPTER, &codex::ADAPTER];

pub fn lookup(name: &str) -> Option<&'static Adapter> {
    ADAPTERS
        .iter()
        .copied()
        .find(|adapter| adapter.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_comes_from_any_flag_form() {
        let args = |items: &[&str]| items.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(
            model_arg(&args(&["--model", "opus"])).as_deref(),
            Some("opus")
        );
        assert_eq!(
            model_arg(&args(&["-p", "--model=sonnet"])).as_deref(),
            Some("sonnet")
        );
        assert_eq!(model_arg(&args(&["-m", "gpt"])).as_deref(), Some("gpt"));
        assert_eq!(model_arg(&args(&["-p", "hi"])), None);
    }

    #[test]
    fn known_clis_are_registered_and_unknown_ones_are_not() {
        assert!(lookup("claude").is_some_and(|adapter| adapter.switching.is_some()));
        assert!(lookup("codex").is_some_and(|adapter| adapter.switching.is_none()));
        assert!(lookup("nonesuch").is_none());
    }
}
