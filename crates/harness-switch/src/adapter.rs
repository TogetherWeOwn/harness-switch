use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::config::Account;
use crate::private::LaunchFile;
use crate::proc::Output;
use crate::rewrite::LazyView;
use crate::usage::{OpenWeek, Quota, UsageUpdate, Window};
use crate::{antigravity, claude, codex};

/// What one stdout line of a supervised CLI means to the switcher.
#[derive(Debug, Clone, PartialEq)]
pub enum Signal {
    Pass,
    Usage(UsageUpdate),
    /// An event can report weekly use without proving that the subscription has room.
    ClaudeWeek(Option<OpenWeek>, UsageUpdate),
    Rejected(UsageUpdate),
    /// Every window the account has now. One recorded earlier that is not among them is gone.
    FullUsage {
        update: UsageUpdate,
        limited: bool,
        confirmed_usable: bool,
    },
    BillingSuspended {
        session: Option<String>,
        turn_end: bool,
    },
    LimitReached {
        resets_at: Option<i64>,
        /// The session the limit stopped, when the limit line names it.
        session: Option<String>,
        /// The host request it answers, when the limit line is such an answer.
        request_id: Option<String>,
    },
    /// One model's own weekly window ran out. The account keeps serving the other models.
    ModelLimitReached {
        name: String,
        window: Window,
        session: Option<String>,
    },
    Disabled {
        session: Option<String>,
        request_id: Option<String>,
    },
    /// The account does not have this model. A failure that says less, such as that the model is busy, is no such signal.
    ModelRefused {
        model: String,
    },
    /// The CLI has no sign-in, or one that its provider took back for good.
    SignedOut {
        session: Option<String>,
    },
    /// The CLI cannot sign in, which need not be the account's fault: it can be for want of a network, or of a key for another
    /// provider.
    Unauthenticated,
    SessionId(String),
    /// The answer to a host request.
    Response {
        id: String,
        /// The session it names.
        session: Option<String>,
        /// Whether the CLI refused the request.
        refused: bool,
        /// Whether it did so because it cannot sign in, as in [`Signal::Unauthenticated`].
        unauthenticated: bool,
        /// Whether it says how a turn ended, as only the answer to a prompt does.
        ends_turn: bool,
        /// The host stopped that turn, perhaps before the CLI asked its model anything.
        cancelled: bool,
        /// The MCP servers the CLI would not take, though it took the request.
        left_out: Vec<String>,
    },
    /// A question: a request of the CLI's own, which the host answers.
    Asks {
        id: String,
        /// The host's request it is about, when it names one.
        about: Option<String>,
    },
    /// The CLI cancels its question `id`.
    Withdraws {
        id: String,
        /// Whether the question is over then. In ACP the host still has to answer it.
        over: bool,
    },
    /// A turn began, which need not take a prompt from the host.
    TurnStart,
    /// A turn finished: the session is active, so its account binding stays fresh.
    TurnEnd,
}

impl Signal {
    /// The id of the host request the line answers.
    pub fn answers(&self) -> Option<&str> {
        match self {
            Self::Response { id, .. } => Some(id),
            Self::LimitReached { request_id, .. } | Self::Disabled { request_id, .. } => {
                request_id.as_deref()
            }
            _ => None,
        }
    }

    /// Whether it says that a prompt's turn ended as it should, which takes an answer of the model.
    pub fn ends_turn_well(&self) -> bool {
        matches!(
            self,
            Self::Response {
                refused: false,
                ends_turn: true,
                cancelled: false,
                ..
            }
        )
    }

    /// Whether the line can be the answer to a prompt. A refusal can answer any request.
    pub fn can_answer_prompt(&self) -> bool {
        !matches!(
            self,
            Self::Response {
                refused: false,
                ends_turn: false,
                ..
            }
        )
    }
}

/// Whether a stdin line must be replayed to a new child after a switch.
#[derive(Debug, Clone, PartialEq)]
pub enum Replay {
    /// Setup the new child needs too, in the order the host sent it. Of the requests the CLI accepts in one `slot`, only
    /// the last one sent counts; one it refuses is dropped. The new child's answer is shown to the host only when it has
    /// none yet.
    Keep {
        slot: String,
        /// It adds to the earlier ones in its slot instead, so the new child needs them all.
        merges: bool,
        request_id: String,
        opens: Opens,
    },
    /// A prompt. As with `Once`, no later child gets it.
    Prompt {
        request_id: String,
        /// The session it runs in.
        session: Option<String>,
    },
    /// Any other request. No later child gets it, because running it twice could do harm.
    Once {
        request_id: String,
        opens: Opens,
        cancels: Option<Cancels>,
        /// It only reads, so nobody has to check what it did.
        reads: bool,
    },
    Cancel(Cancels),
    /// A message that a turn answers, in a CLI whose host never names a turn.
    Turn,
    /// The host's answer to a question of the CLI's. A CLI may need it before it answers its setup.
    Answer {
        /// The question's id, when it names one.
        id: Option<String>,
    },
    No,
}

/// What a line of the host cancels.
#[derive(Debug, Clone, PartialEq)]
pub enum Cancels {
    /// The open request with this id.
    Request(String),
    /// Every prompt of this session so far.
    Session(String),
    /// The turn that runs, in a CLI whose host never names it.
    Turn,
}

/// What a line shows of a session's turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shown {
    /// Work of the model.
    Work,
    /// The CLI's own words that the turn failed.
    Failure {
        /// Because the account hit its usage limit.
        limit: bool,
    },
}

/// Which session a request opens once the CLI accepts it.
#[derive(Debug, Clone, PartialEq)]
pub enum Opens {
    Nothing,
    Session(String),
    /// Only the answer names it.
    Unnamed,
}

impl Opens {
    /// The session, given the one the answer names. A name in the answer to any other request opens nothing.
    pub fn session(&self, named: Option<String>) -> Option<String> {
        match self {
            Self::Nothing => None,
            Self::Session(session) => named.or_else(|| Some(session.clone())),
            Self::Unnamed => named,
        }
    }
}

impl Replay {
    pub fn cancels(&self) -> Option<&Cancels> {
        match self {
            Self::Cancel(cancels) => Some(cancels),
            Self::Once { cancels, .. } => cancels.as_ref(),
            _ => None,
        }
    }

    /// The id the CLI's answer will have.
    pub fn request_id(&self) -> Option<&str> {
        match self {
            Self::Keep { request_id, .. }
            | Self::Prompt { request_id, .. }
            | Self::Once { request_id, .. } => Some(request_id),
            Self::Cancel(_) | Self::Turn | Self::Answer { .. } | Self::No => None,
        }
    }
}

/// The model a request gives a session.
#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    /// `None` when the request names none, because the CLI has only one or because it is new.
    pub session: Option<String>,
    /// `None` is the CLI's own default, which depends on the account, so it could be any model.
    pub model: Option<String>,
}

/// What a CLI needs to provide for harness-switch to move a running session to another account.
pub struct Switching {
    /// Whether this start can move to another account. One that cannot is observed instead.
    pub moves: fn(&[OsString]) -> bool,
    /// Whether a start continues an earlier conversation, with or without naming its session id.
    pub continues: fn(&[OsString]) -> bool,
    /// Whether a start runs on a copy of the session it names, so only the CLI's own lines name the one that runs.
    pub forks: fn(&[OsString]) -> bool,
    pub resume_args: fn(&[OsString], &str) -> Vec<OsString>,
    /// The files a start's arguments name that the host may remove or replace once the CLI has read them.
    pub launch_files: fn(&[OsString]) -> Vec<LaunchFile>,
    /// Whether the host drives this start with requests on stdin. If not, its work is in its arguments, which the next child
    /// would run again, and stdin is data.
    pub driven: fn(&[OsString]) -> bool,
    /// The message that carries on a turn whose limit names no request. `None` when nothing does, so it ends there.
    pub continue_line: Option<fn(&str) -> Vec<u8>>,
    pub replay: fn(&[u8]) -> Replay,
    /// What a stdout line shows of a turn, with its session, for a CLI that ends a failed prompt as it ends an answered one.
    pub shown: fn(&[u8]) -> Option<(String, Shown)>,
    /// Makes an id from a number, of the same kind as the id it replaces.
    pub new_id: fn(&str, u32) -> String,
    /// A request, its answer or its cancellation with this request id. `None` when it has that id or cannot have it.
    pub with_id: fn(&[u8], &str) -> Option<Vec<u8>>,
    /// A question of the CLI's with this id for the host's request it is about. `None` as for `with_id`.
    pub with_about: fn(&[u8], &str) -> Option<Vec<u8>>,
    /// The answer to the CLI's question with this id when the host cannot be asked.
    pub dismissed: fn(&str) -> Vec<u8>,
    /// Tells the host that nobody waits for its answer to the question with this id any more.
    pub withdrawn: fn(&str) -> Vec<u8>,
    /// A kept line the old child had accepted as the new child gets it, given the session it moves.
    pub reopen: fn(&[u8], &str) -> Vec<u8>,
    /// What a kept line does to its session's model. `None` when it leaves that as it is.
    pub chosen_model: fn(&[u8]) -> Option<Choice>,
    /// The error the host gets for the request with this id when no child is left to answer it, with this text.
    pub unanswered: fn(&str, &str) -> Vec<u8>,
    /// The answer to the request with this id when the host cancelled it and no child will answer it. The flag tells a
    /// prompt from any other request.
    pub cancelled: fn(&str, bool) -> Vec<u8>,
}

/// What such an error says of a request a child got.
pub const UNANSWERED: &str = "harness-switch: the CLI stopped before it answered this request. It may have run, so check \
                              its outcome before you repeat it.";
/// What it says of one that no child got.
pub const UNSENT: &str =
    "harness-switch: the CLI stopped before it got this request, so this request did not run.";

/// A run of the CLI that asks about an account and starts no session there.
pub struct Check {
    pub args: &'static [&'static str],
    /// What the CLI reads. It gets no more until it has answered, and an empty text means no stdin.
    pub stdin: &'static str,
    /// Whether its stdout reports usage, for a CLI whose sessions do not. Such a check runs on every account, any other only
    /// on one that is signed out, in doubt or never seen signed in.
    pub reports_usage: bool,
    /// `None` until the output has the answer.
    pub sign_in: fn(&Output) -> Option<SignIn>,
}

/// A run of the CLI that lists the models its account has. It starts no session.
pub struct ModelList {
    pub args: &'static [&'static str],
    /// As in [`Check::stdin`].
    pub stdin: &'static str,
    /// Each id with the name the CLI shows for it. `None` until the output has the answer, and empty when that does not say
    /// what the account's own plan has.
    pub listed: fn(&Output) -> Option<BTreeMap<String, String>>,
}

/// A run of the CLI that says how a session's last turn ended. It starts no turn.
pub struct LastTurn {
    pub args: &'static [&'static str],
    /// As in [`Check::stdin`], for this session.
    pub stdin: fn(&str) -> String,
    /// When the turn began, in milliseconds, and what its end says: [`Signal::TurnEnd`] when it ended well. `None` until the
    /// output has the answer.
    pub ended: fn(&Output) -> Option<(i64, Signal)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignIn {
    Works,
    Gone,
    /// The CLI cannot tell, as without a network.
    Unknown,
}

/// Tells a prompt from the other lines the host sends on stdin.
pub type IsPrompt = fn(&[u8]) -> bool;

/// How a CLI is pointed at an account home.
pub enum HomeVia {
    /// The CLI reads its home from this environment variable, and its config from the same home. For an added account the
    /// function turns off what would send the account's sign-in elsewhere, or says why it cannot.
    Env(
        &'static str,
        fn(&mut Command, &Path, &[OsString]) -> Result<(), String>,
    ),
    /// The CLI has no such variable: this adds the caller's arguments with whatever arguments and environment pick
    /// the home, or says why it cannot.
    Custom(fn(&mut Command, &Path, &[OsString]) -> Result<(), String>),
}

/// Everything that differs between vendor CLIs. One static entry per CLI.
pub struct Adapter {
    pub name: &'static str,
    /// The CLI's own command name: the default `binary`, and a second name `harness-switch <cli>` accepts.
    pub program: &'static str,
    pub home: HomeVia,
    /// Variables that send the CLI to another endpoint or credential instead of the account's own
    /// sign-in. Removed by name at launch, never read, so the picked account is the one that runs.
    pub route_env: &'static [&'static str],
    /// The variable a caller sets to give the CLI another home, if the CLI has one.
    pub home_env: Option<&'static str>,
    /// Where the CLI keeps its state when nothing in the environment says otherwise.
    pub builtin_home: fn() -> Option<PathBuf>,
    /// Directories inside an account home that every account shares, so a session can resume on another account.
    pub shared_dirs: &'static [&'static str],
    /// Entries of the caller's own home that an added account's home links to, for a CLI that reads its config and its
    /// sign-in from the same home, so a start on that account changes only the sign-in.
    pub caller_config: &'static [&'static str],
    pub login_args: &'static [&'static str],
    /// Invocations that use no account, such as the version or the updater. They run as the bare CLI would.
    pub account_free: fn(&[OsString]) -> bool,
    /// Whether this invocation's stdout is a JSON-lines stream that `classify` can read.
    pub supervise: fn(&[OsString]) -> bool,
    /// Whether the user's settings decide if this supervised start prints its events, in one array, or only a result. Then
    /// only such an array is read, and a lone result only by `served`. The output is passed on as it is, and the start never
    /// primes.
    pub settings_decide: fn(&[OsString]) -> bool,
    /// The id of the session a start goes on with, when its arguments name one.
    pub session_id_arg: fn(&[OsString]) -> Option<String>,
    /// How to see the prompts of a supervised start on its stdin. `None` when they are not there or cannot be told: then
    /// the start counts as one itself.
    pub prompts: fn(&[OsString]) -> Option<IsPrompt>,
    /// The model a start names in its arguments.
    pub model_arg: fn(&[OsString]) -> Option<String>,
    /// The limits a start or session on this model counts against.
    pub quota: fn(&str) -> Quota,
    /// Whether this start only prints the account's usage, which takes none.
    pub shows_usage: fn(&[OsString]) -> bool,
    pub classify: fn(&[u8]) -> Signal,
    /// Whether a stdout line of such a stream shows that the account serves the session's turn: the model answered. A CLI's
    /// own words, such as a limit, a missing sign-in or the session's name, are no such line.
    pub served: fn(&[u8]) -> bool,
    /// Whether a start runs the prompt it is given and ends, so that its exit code says whether that worked.
    pub one_shot: fn(&[OsString]) -> bool,
    /// Fills a stdout line's usage numbers and reset times with the pool's, keeping the CLI's own shape. `None` keeps
    /// the line as it is.
    pub rewrite: fn(&[u8], &LazyView) -> Option<Vec<u8>>,
    /// `None` means the CLI only picks its account at launch: its stream is observed, never switched.
    pub switching: Option<Switching>,
    pub check: Check,
    /// `None` for a CLI whose list does not depend on the account.
    pub models: Option<ModelList>,
    /// For a CLI that keeps how a session's last turn ended. Such a session goes on with the model of that turn unless a start
    /// names another.
    pub last_turn: Option<LastTurn>,
}

impl Adapter {
    /// Whether a new session needs room in the week too, because it cannot move when that runs out. Claude Code's never do,
    /// not even its `-p` text runs, which cannot move either.
    pub fn needs_week_room(&self, args: &[OsString]) -> bool {
        self.switching
            .as_ref()
            .is_none_or(|switching| !(switching.driven)(args))
    }

    /// The caller's own home: the home variable when it is set, else the built-in one.
    pub fn default_home(&self) -> Option<PathBuf> {
        self.home_env
            .and_then(std::env::var_os)
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .or_else(self.builtin_home)
    }

    /// `binary args` on `account`, with inherited route overrides dropped.
    pub fn command(
        &self,
        binary: &Path,
        account: &Account,
        args: &[OsString],
    ) -> Result<Command, String> {
        let mut command = Command::new(binary);
        for name in self.route_env {
            command.env_remove(name);
        }
        match self.home {
            HomeVia::Env(name, turn_routes_off) => {
                command.env(name, &account.home);
                if account.is_added(self) {
                    turn_routes_off(&mut command, &account.home, args)?;
                }
                command.args(args);
            }
            HomeVia::Custom(point) => point(&mut command, &account.home, args)?,
        }
        Ok(command)
    }
}

/// `default` stands for the CLI's own default model, as no name at all does.
pub fn named_model(name: &str) -> Option<String> {
    (name != "default").then(|| name.to_owned())
}

/// The model a launch asks for with `--model x`, `--model=x` or `-m x`, for `agy` also with `-model`.
pub fn model_arg(args: &[OsString]) -> Option<String> {
    let mut iter = args.iter().filter_map(|arg| arg.to_str());
    while let Some(arg) = iter.next() {
        if ["--model", "-model", "-m"].contains(&arg) {
            return iter.next().and_then(named_model);
        }
        let value = arg
            .strip_prefix("--model=")
            .or_else(|| arg.strip_prefix("-model="));
        if let Some(value) = value {
            return named_model(value);
        }
    }
    None
}

pub static ADAPTERS: &[&Adapter] = &[&claude::ADAPTER, &codex::ADAPTER, &antigravity::ADAPTER];

/// The adapter called `name`, by its own name or by its CLI's command name (`agy` for Antigravity).
pub fn lookup(name: &str) -> Option<&'static Adapter> {
    ADAPTERS
        .iter()
        .copied()
        .find(|adapter| adapter.name == name || adapter.program == name)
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
        assert_eq!(
            model_arg(&args(&["-model=claude"])).as_deref(),
            Some("claude")
        );
        assert_eq!(model_arg(&args(&["-p", "hi"])), None);
        assert_eq!(model_arg(&args(&["--model", "default"])), None);
    }

    #[test]
    fn known_clis_are_registered_and_unknown_ones_are_not() {
        assert!(lookup("claude").is_some_and(|adapter| adapter.switching.is_some()));
        assert!(lookup("codex").is_some_and(|adapter| adapter.switching.is_none()));
        for name in ["antigravity", "agy"] {
            assert!(lookup(name).is_some_and(|adapter| adapter.name == "antigravity"));
        }
        assert!(lookup("nonesuch").is_none());
    }
}
