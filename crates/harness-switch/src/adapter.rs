use std::ffi::OsString;
use std::path::PathBuf;

use crate::usage::UsageUpdate;
use crate::{claude, codex};

/// What one stdout line of a supervised CLI means to the switcher.
#[derive(Debug, Clone, PartialEq)]
pub enum Signal {
    Pass,
    Usage(UsageUpdate),
    Rejected(UsageUpdate),
    LimitReached { resets_at: Option<i64> },
    SessionId(String),
    ReplayResponse(String),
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
    pub resume_args: fn(&[OsString], &str) -> Vec<OsString>,
    pub continue_line: fn(&str) -> Vec<u8>,
    pub replay: fn(&[u8]) -> Replay,
}

/// Everything that differs between vendor CLIs. One static entry per CLI.
pub struct Adapter {
    pub name: &'static str,
    pub home_env: &'static str,
    pub default_home: fn() -> Option<PathBuf>,
    /// Directories inside an account home that every account shares, so a session can resume on another account.
    pub shared_dirs: &'static [&'static str],
    pub login_args: &'static [&'static str],
    /// Whether this invocation's stdout is a JSON-lines stream that `classify` can read.
    pub supervise: fn(&[OsString]) -> bool,
    pub classify: fn(&[u8]) -> Signal,
    /// `None` means the CLI only picks its account at launch: its stream is observed, never switched.
    pub switching: Option<Switching>,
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
    fn known_clis_are_registered_and_unknown_ones_are_not() {
        assert!(lookup("claude").is_some_and(|adapter| adapter.switching.is_some()));
        assert!(lookup("codex").is_some_and(|adapter| adapter.switching.is_none()));
        assert!(lookup("nonesuch").is_none());
    }
}
