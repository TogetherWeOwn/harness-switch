//! The Antigravity CLI (`agy`) adapter. Every account shares `conversations` and `brain`, so when an account runs out
//! of quota, the conversation goes on on the next one. A prompt that `agy` had never runs again there.
//!
//! `agy` has no documented way to use another home folder. Until google-antigravity/antigravity-cli#155 ships one,
//! [`point_at_home`] uses the undocumented `--app_data_dir` flag, and checks before every start that `agy` still
//! honors it. When #155 ships, that function is the one place to change.
//!
//! Shapes come from `agy` 1.5.27's own output: `agy usage --json` (one JSON object, quota under
//! `command.data.groups[].buckets[]` with `remaining_fraction` 0..1 and `reset_time` RFC 3339 UTC), and the
//! `-p --output-format stream-json` result line (`{"event":"result","result":{"status":"ERROR","error":…}}`).
//! The quota message is the CLI's own text ("You have exhausted your quota on this model.").
//!
//! `agy acp` speaks JSON-RPC on stdio. A move there resumes the session on the next account with `session/resume`,
//! which `agy` 1.5.27 advertises and which restores a session without replaying its history.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use serde_json::Value;
use serde_json::value::RawValue;

use crate::adapter::{
    Adapter, Cancels, Check, Choice, HomeVia, IsPrompt, ModelList, Opens, Replay, Shown, SignIn,
    Signal, Switching, model_arg,
};
use crate::proc::Output;
use crate::rewrite::{LazyView, Line, entries, field, items, string, string_field};
use crate::usage::{Quota, UsageUpdate, Window};
use crate::{clock, proc};

pub static ADAPTER: Adapter = Adapter {
    name: "antigravity",
    program: "agy",
    home: HomeVia::Custom(point_at_home),
    // Documented in the agy changelog: an API key or Application Default Credentials replace the account's sign-in.
    // `CLOUD_CODE_URL` is not documented: agy 1.6.3 sends the sign-in to the address in it.
    route_env: &["GEMINI_API_KEY", "AGY_ADC_AUTH", "CLOUD_CODE_URL"],
    home_env: None,
    builtin_home: default_home,
    shared_dirs: &["conversations", "brain"],
    caller_config: &[],
    // `agy usage` answers "Launch the CLI without arguments to sign in".
    login_args: &[],
    account_free,
    supervise,
    settings_decide: |_| false,
    session_id_arg,
    prompts,
    model_arg,
    quota,
    shows_usage,
    classify,
    served,
    one_shot: |args| {
        let mut flags = args.iter().filter_map(|arg| flag_name(arg.to_str()?));
        flags.any(|(name, _)| ["p", "print", "prompt"].contains(&name))
    },
    rewrite,
    switching: Some(Switching {
        moves,
        continues,
        forks: |_| false,
        // Only `agy acp` moves, and the host's own requests open its session there.
        resume_args: |args, _| args.to_vec(),
        // `agy acp` gets its MCP servers in the host's requests, and its settings in a folder that it keeps using.
        launch_files: |_| Vec::new(),
        // In print mode the prompt is an argument.
        driven: is_acp,
        continue_line: None,
        replay,
        shown,
        new_id,
        with_id,
        with_about,
        dismissed,
        withdrawn,
        reopen,
        chosen_model,
        unanswered,
        cancelled,
    }),
    check: Check {
        args: USAGE_ARGS,
        stdin: "",
        reports_usage: true,
        sign_in,
    },
    models: Some(ModelList {
        args: &["models"],
        stdin: "",
        listed,
    }),
    last_turn: None,
};

/// One `id<TAB>name` per line. Without a sign-in or a network `agy` prints only an error, and that to stderr.
fn listed(output: &Output) -> Option<BTreeMap<String, String>> {
    let text = String::from_utf8_lossy(&output.stdout);
    let models = text.lines().filter_map(|line| line.split_once('\t'));
    let trimmed = |text: &str| text.trim().to_owned();
    Some(
        models
            .map(|(id, name)| (trimmed(id), trimmed(name)))
            .collect(),
    )
}

/// The log goes to stderr, because only there does `agy` say why it has no sign-in.
#[cfg(not(windows))]
const USAGE_ARGS: &[&str] = &["--log-file=/dev/stderr", "usage", "--json"];
#[cfg(windows)]
const USAGE_ARGS: &[&str] = &["usage", "--json"];

/// `agy` 1.6.3 asks for a sign-in in the same words when it has none, when Google revoked it, when Google's token service
/// fails and when there is no network. Its log tells them apart: it names a refusal, and says nothing of a token it has not.
fn sign_in(output: &Output) -> Option<SignIn> {
    let said = |text: &str| contains(&output.stderr, text.as_bytes());
    let gone = !cfg!(windows)
        && said("Please sign in to view account usage")
        && (said(r#"saved token invalid: oauth2: "invalid_grant""#) || !said("keyringAuth:"));
    Some(if gone { SignIn::Gone } else { SignIn::Unknown })
}

fn gemini_root() -> Option<PathBuf> {
    std::env::home_dir().map(|home| home.join(".gemini"))
}

fn default_home() -> Option<PathBuf> {
    gemini_root().map(|root| root.join("antigravity-cli"))
}

fn is_acp(args: &[OsString]) -> bool {
    args.first().is_some_and(|arg| arg == "acp")
}

/// `agy acp --login` signs in whatever home the caller named, so it stays the caller's own, never an account's.
fn account_free(args: &[OsString]) -> bool {
    let flagged = |wanted: &[&str]| {
        args.iter()
            .filter_map(|arg| arg.to_str().and_then(flag_name))
            .any(|(name, _)| wanted.contains(&name))
    };
    (is_acp(args) && flagged(&["login", "help", "h"]))
        || matches!(
            args.first().and_then(|arg| arg.to_str()),
            Some("--version" | "update" | "changelog" | "help" | "--help" | "-h")
        )
}

/// The folder an app names for agy's own files, as T3 Code does with `acp --gemini-dir <profile> --app-data-dir
/// antigravity-acp`. The app's settings and MCP servers live under `--gemini-dir`, so it stays. `--app-data-dir` holds
/// the sign-in and conversations, so the account's home replaces it.
struct CallerHome {
    rest: Vec<OsString>,
    gemini_dir: Option<PathBuf>,
    named: bool,
}

const APP_DATA_FLAGS: [&str; 2] = ["app-data-dir", "app_data_dir"];
const GEMINI_DIR_FLAGS: [&str; 2] = ["gemini-dir", "gemini_dir"];

fn caller_home(args: &[OsString]) -> CallerHome {
    let mut home = CallerHome {
        rest: Vec::new(),
        gemini_dir: None,
        named: false,
    };
    let mut iter = args.iter().peekable();
    while let Some(arg) = iter.next() {
        let flag = arg.to_str().and_then(flag_name);
        let Some((name, inline)) = flag
            .filter(|(name, _)| APP_DATA_FLAGS.contains(name) || GEMINI_DIR_FLAGS.contains(name))
        else {
            home.rest.push(arg.clone());
            continue;
        };
        home.named = true;
        let value = inline.map(OsString::from).or_else(|| {
            iter.next_if(|next| !next.to_str().is_some_and(|n| n.starts_with('-')))
                .cloned()
        });
        if GEMINI_DIR_FLAGS.contains(&name) {
            home.rest.push(arg.clone());
            if inline.is_none() {
                home.rest.extend(value.clone());
            }
            home.gemini_dir = value.map(PathBuf::from);
        }
    }
    home
}

/// `--app_data_dir` must be relative: `agy` resolves it against its Gemini folder.
fn app_data_dir_flag(root: Option<&Path>, home: &Path) -> Result<OsString, String> {
    let root = root
        .and_then(|root| std::path::absolute(root).ok())
        .or_else(gemini_root);
    let relative = root
        .zip(std::path::absolute(home).ok())
        .and_then(|(root, home)| relative_path(&root, &home))
        .ok_or_else(|| {
            format!(
                "cannot reach {} from agy's Gemini folder; keep Antigravity accounts on the same drive",
                home.display()
            )
        })?;
    let mut flag = OsString::from("--app_data_dir=");
    flag.push(relative);
    Ok(flag)
}

fn relative_path(from: &Path, to: &Path) -> Option<PathBuf> {
    let (from, to): (Vec<_>, Vec<_>) = (from.components().collect(), to.components().collect());
    if from.first() != to.first()
        || !matches!(
            from.first(),
            Some(Component::RootDir | Component::Prefix(_))
        )
    {
        return None;
    }
    let shared = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut relative: PathBuf = from[shared..]
        .iter()
        .map(|_| Component::ParentDir)
        .collect();
    relative.extend(&to[shared..]);
    Some(relative)
}

/// Every other home gets the undocumented `--app_data_dir` (until google-antigravity/antigravity-cli#155) and a
/// disabled session bus: `agy` then keeps the sign-in in a file inside that home instead of the one system
/// keyring entry it shares across folders (google-antigravity/antigravity-cli#1610).
fn point_at_home(command: &mut Command, home: &Path, args: &[OsString]) -> Result<(), String> {
    let canonical =
        |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let caller = caller_home(args);
    let default = default_home().is_some_and(|default| canonical(&default) == canonical(home));
    if default && !caller.named {
        command.args(args);
        return Ok(());
    }
    if !default {
        keyring_is_per_home()?;
    }
    let flag = app_data_dir_flag(caller.gemini_dir.as_deref(), home)?;
    if !default {
        override_still_works(command.get_program())?;
        command.env("DBUS_SESSION_BUS_ADDRESS", "disabled:");
    }
    command.arg(flag).args(caller.rest);
    Ok(())
}

#[cfg(target_os = "linux")]
fn keyring_is_per_home() -> Result<(), String> {
    Ok(())
}

/// macOS and Windows give `agy` a system keychain that no environment variable turns off.
#[cfg(not(target_os = "linux"))]
fn keyring_is_per_home() -> Result<(), String> {
    Err("on this system agy keeps its sign-in in the system keychain, one entry for every folder, so \
         harness-switch cannot keep Antigravity accounts apart here; use agy's default account only"
        .to_owned())
}

const PROBE_CONVERSATION: &str = "00000000-0000-4000-8000-00000000a9e0";
const PROBE_WAIT: Duration = Duration::from_secs(30);

/// Plants a conversation in a scratch folder and asks `agy` (offline) to list that folder's conversations. If it
/// lists another folder's instead, `--app_data_dir` stopped working and an account could run on the wrong sign-in.
fn override_still_works(program: &OsStr) -> Result<(), String> {
    // Refresh and launch can both need the check. Only this process may reuse its result.
    static VERDICT: OnceLock<Result<(), String>> = OnceLock::new();
    VERDICT
        .get_or_init(|| {
            let probe = std::env::temp_dir()
                .join(format!("harness-switch-agy-probe-{}", std::process::id()));
            let listed = probe_lists_planted(program, &probe);
            let _ = fs::remove_dir_all(&probe);
            match listed {
                Ok(true) => Ok(()),
                Ok(false) => Err(
                    "this agy version ignores --app_data_dir, so accounts would share one sign-in; not starting it. \
                     Use agy's default account only, or install an agy version that honors --app_data_dir (google-antigravity/antigravity-cli#155)"
                        .to_owned(),
                ),
                Err(error) => Err(format!(
                    "cannot check agy's per-account home: {error}; run `{} conversations list` to investigate",
                    Path::new(program).display()
                )),
            }
        })
        .clone()
}

fn probe_lists_planted(program: &OsStr, probe: &Path) -> Result<bool, String> {
    let conversations = probe.join("conversations");
    fs::create_dir_all(&conversations)
        .and_then(|()| fs::write(conversations.join(format!("{PROBE_CONVERSATION}.db")), b""))
        .map_err(|e| format!("cannot write {}: {e}", probe.display()))?;
    let mut command = Command::new(program);
    command
        .arg(app_data_dir_flag(None, probe)?)
        .args(["conversations", "list"])
        .env("DBUS_SESSION_BUS_ADDRESS", "disabled:");
    let started = std::time::Instant::now();
    let output = proc::ask(&command, "", PROBE_WAIT, |_| true).ok_or_else(|| {
        let display = Path::new(program).display();
        if started.elapsed() >= PROBE_WAIT {
            format!(
                "{display} conversations list did not answer within {}s; wait for the machine to settle and retry",
                PROBE_WAIT.as_secs()
            )
        } else {
            format!("{display} conversations list did not answer; check that `{display}` is installed and executable")
        }
    })?;
    if output.stdout.is_empty()
        && let Some(detail) = String::from_utf8_lossy(&output.stderr)
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
    {
        return Err(format!(
            "{} conversations list failed: {detail}",
            Path::new(program).display()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).contains(PROBE_CONVERSATION))
}

fn flag_value<'a>(args: &'a [OsString], flag: &str) -> Option<&'a str> {
    let mut iter = args.iter().filter_map(|arg| arg.to_str());
    while let Some(arg) = iter.next() {
        if arg == flag {
            return iter.next();
        }
        if let Some(value) = arg
            .strip_prefix(flag)
            .and_then(|rest| rest.strip_prefix('='))
        {
            return Some(value);
        }
    }
    None
}

fn supervise(args: &[OsString]) -> bool {
    is_acp(args)
        || args.iter().any(|arg| arg == "--json")
        || matches!(
            flag_value(args, "--output-format"),
            Some("json" | "stream-json")
        )
}

/// A print run has its prompt in its arguments. `agy usage` never has one.
fn prompts(args: &[OsString]) -> Option<IsPrompt> {
    if is_acp(args) {
        Some(|line| matches!(replay(line), Replay::Prompt { .. }))
    } else if shows_usage(args) {
        Some(|_| false)
    } else {
        None
    }
}

fn shows_usage(args: &[OsString]) -> bool {
    args.first().is_some_and(|arg| arg == "usage")
}

fn quota(model: &str) -> Quota {
    let model = model.to_ascii_lowercase();
    if model.starts_with("claude") || model.starts_with("gpt") {
        Quota::ThirdParty
    } else {
        Quota::Main
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

const LIMIT_MESSAGE: &str = "You have exhausted your quota on this model.";
const INDIVIDUAL_LIMIT: &str = "Individual quota reached.";
const DISABLED_MESSAGE: &str =
    "This service has been disabled in this account for violation of Terms of Service";
/// `agy acp` and print mode say this with a sign-in too, while there is no network.
const UNAUTHENTICATED: &str = "Authentication required";
const UNAUTHENTICATED_PRINT: &str = "authentication failed or timed out";
/// How `agy` refuses a `--model`. While it cannot list the account's models it says the same of every one, but then without the
/// list (seen in 1.6.3).
const MODEL_REFUSED: &str = "invalid model selection (--model \"";
const PARSE_MARKERS: [&[u8]; 5] = [
    b"remaining_fraction",
    UNAUTHENTICATED_PRINT.as_bytes(),
    LIMIT_MESSAGE.as_bytes(),
    INDIVIDUAL_LIMIT.as_bytes(),
    DISABLED_MESSAGE.as_bytes(),
];
const SESSION_PREFIXES: [&[u8]; 3] = [
    br#"{"event":"init""#,
    br#"{"event":"result""#,
    br#"{"conversation_id""#,
];

fn is_quota_error(error: &str) -> bool {
    error.contains(LIMIT_MESSAGE) || error.contains(INDIVIDUAL_LIMIT)
}

fn quota_reset(error: &str) -> Option<i64> {
    let (_, warning) = error.split_once(INDIVIDUAL_LIMIT)?;
    let (_, remaining) = warning.split_once("Resets in ")?;
    let mut time = remaining
        .split(|c: char| !c.is_ascii_digit() && !matches!(c, 'h' | 'm' | 's'))
        .next()?;
    let mut seconds = 0i64;
    for (unit, multiplier) in [('h', 3600), ('m', 60), ('s', 1)] {
        if let Some((count, rest)) = time.split_once(unit) {
            let count = count.parse::<i64>().ok()?;
            seconds = seconds.checked_add(count.checked_mul(multiplier)?)?;
            time = rest;
        }
    }
    if !time.is_empty() || seconds == 0 {
        return None;
    }
    clock::now().checked_add(seconds)
}

fn refused_model(error: &str) -> Option<&str> {
    let (model, why) = error.strip_prefix(MODEL_REFUSED)?.split_once('"')?;
    let lacks = why.contains(" is not recognized as a known model")
        && why.contains("\nAvailable models:\n");
    lacks.then_some(model)
}

fn session_of(id: &Value) -> Option<String> {
    id.as_str().filter(|id| !id.is_empty()).map(str::to_owned)
}

fn conversation(value: &Value) -> Option<String> {
    session_of(&value["conversation_id"])
}

/// A request id as `replay` and `classify` compare it. A null id tells no request from another.
fn id_text(id: &RawValue) -> Option<String> {
    let id: Value = serde_json::from_str(id.get()).ok()?;
    (!id.is_null()).then(|| id.to_string())
}

fn session_in(params: Option<&&RawValue>) -> Option<String> {
    string_field(params?, "sessionId").filter(|id| !id.is_empty())
}

/// Reads the members one by one, as `replay` does. A line that `Value` cannot hold, such as text with half a surrogate
/// pair, is still about a request.
fn classify_acp(line: &[u8]) -> Signal {
    let Some(line) = Line::new(line) else {
        return Signal::Pass;
    };
    let message = entries(line.root);
    let id = message.get("id").and_then(|id| id_text(id));
    if let Some(method) = message.get("method") {
        let method = string(method);
        let named = || id_text(field(message.get("params")?, "requestId")?);
        return match (id, method.as_deref()) {
            (Some(id), Some(method)) => Signal::Asks {
                id,
                about: (method == FORM).then(named).flatten(),
            },
            (None, Some(CANCEL)) => {
                named().map_or(Signal::Pass, |id| Signal::Withdraws { id, over: false })
            }
            _ => Signal::Pass,
        };
    }
    let Some(id) = id else {
        return Signal::Pass;
    };
    // Only an error may have this member. A CLI that sets it to null reports none.
    let error = message.get("error").map(|error| error.get());
    let error = error.filter(|error| *error != "null");
    if let Some(error) = error.filter(|error| is_quota_error(error)) {
        return Signal::LimitReached {
            resets_at: quota_reset(error),
            session: None,
            request_id: Some(id),
        };
    }
    if error.is_some_and(|error| error.contains(DISABLED_MESSAGE)) {
        return Signal::Disabled {
            session: None,
            request_id: Some(id),
        };
    }
    let result = message.get("result");
    let stopped = result.and_then(|result| string_field(result, "stopReason"));
    Signal::Response {
        id,
        session: session_in(result),
        refused: error.is_some(),
        unauthenticated: error.is_some_and(|error| error.contains(UNAUTHENTICATED)),
        ends_turn: stopped.is_some(),
        cancelled: stopped.as_deref() == Some("cancelled"),
        left_out: Vec::new(),
    }
}

/// `agy acp` answers a prompt that failed with `end_turn` too, and shows the error in a chunk like the model's own. Its format
/// for that chunk is `"\n⚠ %s\n"` (seen in 1.6.4). A reply of the model that starts with the sign has another shape, unless it
/// is one chunk with both line breaks.
fn shown(line: &[u8]) -> Option<(String, Shown)> {
    if !contains(line, br#""session/update""#) {
        return None;
    }
    let line = Line::new(line)?;
    let params = field(line.root, "params");
    let update = field(params?, "update")?;
    let shown = match string_field(update, "sessionUpdate")?.as_str() {
        "agent_message_chunk" => {
            let text = field(update, "content").and_then(|content| string_field(content, "text"));
            let error = text.as_deref().and_then(|text| text.strip_prefix("\n⚠ "));
            match error.and_then(|error| error.strip_suffix('\n')) {
                Some(error) if is_quota_error(error) => Shown::Quota {
                    resets_at: quota_reset(error),
                },
                Some(_) => Shown::Failure,
                None => Shown::Work,
            }
        }
        "agent_thought_chunk" | "tool_call" | "tool_call_update" | "plan" => Shown::Work,
        _ => return None,
    };
    Some((session_in(params.as_ref())?, shown))
}

fn classify(line: &[u8]) -> Signal {
    if contains(line, br#""jsonrpc""#) {
        // Most lines are updates of a session, which need no parsing.
        return if line.starts_with(br#"{"jsonrpc":"2.0","method":"session/update""#) {
            Signal::Pass
        } else {
            classify_acp(line)
        };
    }
    let names_session = SESSION_PREFIXES
        .iter()
        .any(|prefix| line.starts_with(prefix));
    if !names_session && !PARSE_MARKERS.iter().any(|marker| contains(line, marker)) {
        return Signal::Pass;
    }
    let Ok(value) = serde_json::from_slice::<Value>(line) else {
        return Signal::Pass;
    };
    // Stream-json wraps the result object; json and `agy usage --json` print it bare.
    let result = if value["event"] == "result" {
        &value["result"]
    } else {
        &value
    };
    if result["command"]["name"] == "usage" {
        return usage_signal(&result["command"]["data"]["groups"]);
    }
    let failed_with = |message| {
        result["status"] == "ERROR"
            && result["error"]
                .as_str()
                .is_some_and(|error| error.contains(message))
    };
    if result["status"] == "ERROR"
        && let Some(error) = result["error"]
            .as_str()
            .filter(|error| is_quota_error(error))
    {
        return Signal::LimitReached {
            resets_at: quota_reset(error),
            session: conversation(result),
            request_id: None,
        };
    }
    if failed_with(DISABLED_MESSAGE) {
        return Signal::Disabled {
            session: conversation(result),
            request_id: None,
        };
    }
    if failed_with(UNAUTHENTICATED_PRINT) {
        return Signal::Unauthenticated;
    }
    if failed_with(MODEL_REFUSED)
        && let Some(model) = result["error"].as_str().and_then(refused_model)
    {
        return Signal::ModelRefused {
            model: model.to_owned(),
        };
    }
    conversation(result)
        .or_else(|| conversation(&value))
        .map_or(Signal::Pass, Signal::SessionId)
}

/// Only the result of a print run says so. In `agy acp` the answer to a prompt does, which the supervisor matches to its
/// session.
fn served(line: &[u8]) -> bool {
    if !contains(line, br#""SUCCESS""#) {
        return false;
    }
    let value = serde_json::from_slice::<Value>(line).unwrap_or_default();
    let result = if value["event"] == "result" {
        &value["result"]
    } else {
        &value
    };
    // A command that `agy` runs itself succeeds too, in no turn of the model.
    let no_turn = result["num_turns"] == 0;
    result["status"] == "SUCCESS" && !no_turn && conversation(result).is_some()
}

/// agy reads flags Go-style: one or two dashes, and a value after `=` or as the next argument.
fn flag_name(arg: &str) -> Option<(&str, Option<&str>)> {
    let name = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-'))?;
    Some(match name.split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (name, None),
    })
}

const CONVERSATION_FLAGS: [&str; 3] = ["conversation", "resume", "r"];
const CONTINUE_FLAGS: [&str; 2] = ["continue", "c"];

fn session_id_arg(args: &[OsString]) -> Option<String> {
    let mut session = None;
    let mut iter = args.iter().peekable();
    while let Some(arg) = iter.next() {
        if let Some((name, value)) = arg.to_str().and_then(flag_name)
            && CONVERSATION_FLAGS.contains(&name)
        {
            let value = value.or_else(|| {
                iter.next_if(|next| !next.to_str().is_some_and(|n| n.starts_with('-')))
                    .and_then(|next| next.to_str())
            });
            session = value.map(str::to_owned).or(session);
        }
    }
    session
}

fn continues(args: &[OsString]) -> bool {
    args.iter()
        .filter_map(|arg| arg.to_str().and_then(flag_name))
        .any(|(name, _)| CONVERSATION_FLAGS.contains(&name) || CONTINUE_FLAGS.contains(&name))
}

/// With `--input-format stream-json` the host sends its turns on stdin, and which one the limit stopped is unknown, so that
/// start is only observed.
fn moves(args: &[OsString]) -> bool {
    flag_value(args, "--input-format") != Some("stream-json")
}

fn replay(line: &[u8]) -> Replay {
    let Some(line) = Line::new(line) else {
        return Replay::No;
    };
    let message = entries(line.root);
    let method = message.get("method").and_then(|method| string(method));
    let params = message.get("params");
    let Some(id) = message.get("id").and_then(|id| id_text(id)) else {
        let cancels = match method.as_deref() {
            Some(CANCEL) => params
                .and_then(|params| id_text(field(params, "requestId")?))
                .map(Cancels::Request),
            Some("session/cancel") => session_in(params).map(Cancels::Session),
            _ => None,
        };
        return cancels.map_or(Replay::No, Replay::Cancel);
    };
    let Some(method) = method.as_deref() else {
        return Replay::Answer { id: Some(id) };
    };
    let request_id = id;
    let names = session_in(params);
    let slot = match method {
        "session/prompt" => {
            return Replay::Prompt {
                request_id,
                session: names,
            };
        }
        "initialize" | "authenticate" | "session/set_mode" | "session/set_model" => {
            method.to_owned()
        }
        "session/new" | "session/load" | "session/resume" => "session".to_owned(),
        "session/set_config_option" => {
            let option = params.and_then(|params| field(params, "configId"));
            format!("{method}:{}", option.map_or("", RawValue::get))
        }
        _ => {
            let forks = method == "session/fork";
            let opens = if forks {
                Opens::Unnamed
            } else {
                Opens::Nothing
            };
            // ACP has it cancel the work of the session, as `session/cancel` does.
            let closed = names.filter(|_| method == "session/close");
            return Replay::Once {
                request_id,
                opens,
                cancels: closed.map(Cancels::Session),
                reads: method == "session/list",
            };
        }
    };
    // `session/load` and `session/resume` name the session they open, and their answers do not. With `session/new` it
    // is the other way round.
    let opens = match method {
        "session/load" | "session/resume" => names.map_or(Opens::Unnamed, Opens::Session),
        "session/new" => Opens::Unnamed,
        _ => Opens::Nothing,
    };
    Replay::Keep {
        slot,
        merges: false,
        request_id,
        opens,
    }
}

/// The one notification that names a request. Either side sends it, to cancel a request of its own.
const CANCEL: &str = "$/cancel_request";

/// The one request of the CLI that names a request of the host, unless it is about a session.
const FORM: &str = "elicitation/create";

/// ACP takes a number or a string. A CLI that so far got only one kind from this host keeps getting that. The numbers
/// fit in 32 bits and are far above what a host counts up to.
fn new_id(id: &str, number: u32) -> String {
    if id.starts_with('"') {
        format!(r#""harness-switch-{number}""#)
    } else {
        (2_000_000_000 + number).to_string()
    }
}

fn with_id(line: &[u8], id: &str) -> Option<Vec<u8>> {
    let mut line = Line::new(line)?;
    let message = entries(line.root);
    let method = message.get("method").and_then(|method| string(method));
    let old = if method.as_deref() == Some(CANCEL) {
        field(message.get("params")?, "requestId")?
    } else {
        message.get("id")?
    };
    replace_id(&mut line, old, id);
    line.finish()
}

fn with_about(line: &[u8], id: &str) -> Option<Vec<u8>> {
    let mut line = Line::new(line)?;
    let old = field(field(line.root, "params")?, "requestId")?;
    replace_id(&mut line, old, id);
    line.finish()
}

fn replace_id(line: &mut Line, old: &RawValue, id: &str) {
    if id_text(old).as_deref() != Some(id) {
        line.replace(old, id.to_owned());
    }
}

/// Only a form is about a request. `decline` would say that the user chose.
fn dismissed(id: &str) -> Vec<u8> {
    format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"action\":\"cancel\"}}}}\n")
        .into_bytes()
}

fn withdrawn(id: &str) -> Vec<u8> {
    let params = format!(r#"{{"requestId":{id}}}"#);
    format!("{{\"jsonrpc\":\"2.0\",\"method\":\"{CANCEL}\",\"params\":{params}}}\n").into_bytes()
}

/// The session's opening request becomes `session/resume` of that session: the new account picks it up from the
/// shared conversations without replaying its history to the host.
fn reopen(line: &[u8], session: &str) -> Vec<u8> {
    let Ok(mut value) = serde_json::from_slice::<Value>(line) else {
        return line.to_vec();
    };
    if !matches!(
        value["method"].as_str(),
        Some("session/new" | "session/load")
    ) {
        return line.to_vec();
    }
    let Some(params) = value.get_mut("params").and_then(Value::as_object_mut) else {
        return line.to_vec();
    };
    params.insert("sessionId".to_owned(), session.into());
    value["method"] = "session/resume".into();
    let mut reopened = value.to_string().into_bytes();
    reopened.push(b'\n');
    reopened
}

/// A session starts on the CLI's own default model, also when it is resumed.
fn chosen_model(line: &[u8]) -> Option<Choice> {
    let line = Line::new(line)?;
    let message = entries(line.root);
    let params = message.get("params");
    let named = |key| string_field(params?, key);
    let model = match message.get("method").and_then(|it| string(it))?.as_str() {
        "session/set_model" => named("modelId"),
        "session/set_config_option" if named("configId").as_deref() == Some("model") => {
            named("value")
        }
        "session/new" | "session/load" | "session/resume" => None,
        _ => return None,
    };
    let session = session_in(params);
    Some(Choice { session, model })
}

fn unanswered(id: &str, error: &str) -> Vec<u8> {
    let message = Value::from(error);
    let error = format!(r#"{{"code":-32603,"message":{message}}}"#);
    format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{error}}}\n").into_bytes()
}

/// ACP wants a prompt that was cancelled, in whatever way, to end with this stop reason. A host may show an error to the
/// user.
fn cancelled(id: &str, prompt: bool) -> Vec<u8> {
    let outcome = if prompt {
        r#""result":{"stopReason":"cancelled"}"#
    } else {
        r#""error":{"code":-32800,"message":"Request cancelled"}"#
    };
    format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},{outcome}}}\n").into_bytes()
}

/// The name a bucket is recorded under.
fn bucket_window(id: Option<&str>, window: Option<&str>) -> Option<String> {
    let quota = match id?.split_once('-')?.0 {
        "gemini" => Quota::Main,
        "3p" => Quota::ThirdParty,
        _ => return None,
    };
    match window? {
        "5h" => Some(quota.recorded_as("five_hour")),
        "weekly" => Some(quota.recorded_as("seven_day")),
        _ => None,
    }
}

/// `agy usage --json` shows the pool in its buckets. agy's quota message names no reset time, so this is where the soonest
/// reset shows when every account is out.
fn rewrite(bytes: &[u8], view: &LazyView) -> Option<Vec<u8>> {
    if !contains(bytes, b"remaining_fraction") {
        return None;
    }
    let mut line = Line::new(bytes)?;
    let root = match string_field(line.root, "event").as_deref() {
        Some("result") => field(line.root, "result")?,
        _ => line.root,
    };
    let groups = field(root, "command")
        .and_then(|c| field(c, "data"))
        .and_then(|d| field(d, "groups"))?;
    let view = view();
    for bucket in items(groups)
        .into_iter()
        .filter_map(|group| field(group, "buckets"))
        .flat_map(items)
        .filter(|bucket| field(bucket, "disabled").map(|d| d.get()) != Some("true"))
    {
        let name = bucket_window(
            string_field(bucket, "id").as_deref(),
            string_field(bucket, "window").as_deref(),
        );
        let Some(pooled) = name.and_then(|name| view.pool.windows.get(&name)) else {
            continue;
        };
        let left = field(bucket, "remaining_fraction");
        let resets_at = clock::rfc3339(pooled.resets_at);
        line.set_fraction(left, 1.0 - pooled.used);
        match (field(bucket, "reset_time"), left) {
            (None, Some(left)) => {
                line.insert_after(left, format!(r#","reset_time":"{resets_at}""#))
            }
            (reset, _) => line.set_string(reset, &resets_at, |old| {
                clock::parse_rfc3339_utc(old) == Some(pooled.resets_at)
            }),
        }
    }
    line.finish()
}

/// Every bucket the account has. One that nothing has used yet has no `reset_time`.
fn usage_signal(groups: &Value) -> Signal {
    let buckets = groups
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|group| group["buckets"].as_array())
        .flatten()
        .filter(|bucket| bucket["disabled"] != true);
    let mut windows = BTreeMap::<String, Window>::new();
    for bucket in buckets {
        let name = bucket_window(bucket["id"].as_str(), bucket["window"].as_str());
        let remaining = bucket["remaining_fraction"].as_f64();
        let reset = &bucket["reset_time"];
        let resets_at = match reset.as_str() {
            Some(reset) => clock::parse_rfc3339_utc(reset),
            None => (reset.is_null() && remaining == Some(1.0)).then_some(0),
        };
        let (Some(name), Some(remaining), Some(resets_at)) = (name, remaining, resets_at) else {
            continue;
        };
        let window = Window::new((1.0 - remaining).clamp(0.0, 1.0), resets_at);
        let fuller = windows
            .get(&name)
            .is_none_or(|seen| window.used > seen.used);
        if fuller {
            windows.insert(name, window);
        }
    }
    if windows.is_empty() {
        return Signal::Pass;
    }
    let mut main = Quota::Main.windows(&windows).into_values();
    Signal::FullUsage {
        limited: main.any(|window| window.used >= 1.0),
        update: UsageUpdate {
            windows,
            blocked_until: None,
        },
        confirmed_usable: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const USAGE: &str = include_str!("../tests/fixtures/antigravity_usage.json");
    const RESULT_LIMIT: &str = include_str!("../tests/fixtures/antigravity_result_limit.json");
    const RESULT_PROSE: &str = include_str!("../tests/fixtures/antigravity_result_prose.json");
    const RESULT_DISABLED: &str =
        include_str!("../tests/fixtures/antigravity_result_disabled.json");
    const CONVERSATION: &str = "5f4f5ae2-9519-40ca-add4-f76886ed463d";
    const FAR_RESET: i64 = 4_102_444_800;
    const FAR_WEEK: i64 = 4_103_049_600;

    fn args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    /// What a usage answer records, with each window's use in percent, and whether it says that the Gemini limits are out.
    fn recorded(answer: &str) -> (Vec<(String, f64, i64)>, bool) {
        let signal = classify(answer.as_bytes());
        let Signal::FullUsage {
            update, limited, ..
        } = signal
        else {
            panic!("{signal:?}");
        };
        let percent = |used: f64| (used * 100.0).round();
        let windows = update.windows.into_iter();
        let windows = windows.map(|(name, it)| (name, percent(it.used), it.resets_at));
        (windows.collect(), limited)
    }

    #[test]
    fn usage_json_records_every_bucket_and_only_a_spent_gemini_one_is_a_limit() {
        let buckets = |five_hour: f64, week_3p: f64| {
            [
                ("five_hour".to_owned(), five_hour, FAR_RESET),
                ("five_hour_3p".to_owned(), 0.0, 0),
                ("seven_day".to_owned(), 61.0, FAR_WEEK),
                ("seven_day_3p".to_owned(), week_3p, FAR_WEEK),
            ]
            .to_vec()
        };
        assert_eq!(recorded(USAGE), (buckets(42.0, 90.0), false));
        let spent = |left: &str| USAGE.replacen(left, r#""remaining_fraction":0,"#, 1);
        let gemini = recorded(&spent(r#""remaining_fraction":0.58,"#));
        assert_eq!(gemini, (buckets(100.0, 90.0), true));
        let third_party = recorded(&spent(r#""remaining_fraction":0.1,"#));
        assert_eq!(third_party, (buckets(42.0, 100.0), false));
    }

    #[test]
    fn a_bucket_without_a_reset_time_counts_only_while_it_is_unused() {
        let used = USAGE.replace(r#""remaining_fraction":1}"#, r#""remaining_fraction":0.9}"#);
        let (windows, _) = recorded(&used);
        assert!(windows.iter().all(|(name, ..)| name != "five_hour_3p"));
    }

    #[test]
    fn an_acp_session_has_the_model_its_host_chose_last() {
        let line = |method: &str, params: &str| {
            format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"{method}","params":{{"sessionId":"s",{params}}}}}"#
            )
        };
        let option = |id: &str, value: &str| {
            let params = format!(r#""configId":"{id}","value":"{value}""#);
            line("session/set_config_option", &params)
        };
        let to = |model: Option<&str>| {
            Some(Choice {
                session: Some("s".to_owned()),
                model: model.map(str::to_owned),
            })
        };
        for (line, expected) in [
            (
                option("model", "claude-opus-5-5"),
                to(Some("claude-opus-5-5")),
            ),
            (option("mode", "plan"), None),
            (
                line("session/set_model", r#""modelId":"gemini-4-neon""#),
                to(Some("gemini-4-neon")),
            ),
            (line("session/load", r#""cwd":"/w""#), to(None)),
            (line("session/set_mode", r#""modeId":"plan""#), None),
        ] {
            assert_eq!(chosen_model(line.as_bytes()), expected, "{line}");
        }
    }

    #[test]
    fn the_quota_error_names_its_conversation_and_prose_about_it_is_not_a_limit() {
        let limit = || Signal::LimitReached {
            resets_at: None,
            session: Some(CONVERSATION.to_owned()),
            request_id: None,
        };
        assert_eq!(classify(RESULT_LIMIT.as_bytes()), limit());
        let bare =
            serde_json::from_str::<Value>(RESULT_LIMIT).expect("fixture")["result"].to_string();
        assert_eq!(classify(bare.as_bytes()), limit());
        let session = || Signal::SessionId(CONVERSATION.to_owned());
        assert_eq!(classify(RESULT_PROSE.as_bytes()), session());
        assert_eq!(
            classify(
                format!(r#"{{"event":"init","conversation_id":"{CONVERSATION}"}}"#).as_bytes()
            ),
            session()
        );
        assert_eq!(classify(b"remaining_fraction but not json"), Signal::Pass);
        assert_eq!(
            classify(br#"{"event":"step_update","step_update":{"conversation_id":"x"}}"#),
            Signal::Pass
        );
    }

    #[test]
    fn a_terms_of_service_403_disables_the_account_and_other_403s_pass() {
        let disabled = RESULT_DISABLED.trim_end();
        assert_eq!(
            classify(disabled.as_bytes()),
            Signal::Disabled {
                session: Some(CONVERSATION.to_owned()),
                request_id: None,
            }
        );
        let acp = br#"{"jsonrpc":"2.0","id":3,"error":{"code":-32603,"message":"PERMISSION_DENIED (code 403): This service has been disabled in this account for violation of Terms of Service."}}"#;
        assert_eq!(
            classify(acp),
            Signal::Disabled {
                session: None,
                request_id: Some("3".to_owned()),
            }
        );

        let other = disabled.replace(DISABLED_MESSAGE, "The caller does not have permission");
        assert_eq!(
            classify(other.as_bytes()),
            Signal::SessionId(CONVERSATION.to_owned())
        );
        let other_acp = br#"{"jsonrpc":"2.0","id":3,"error":{"code":-32603,"message":"PERMISSION_DENIED (code 403): The caller does not have permission"}}"#;
        assert_eq!(
            classify(other_acp),
            Signal::Response {
                id: "3".to_owned(),
                session: None,
                refused: true,
                unauthenticated: false,
                ends_turn: false,
                cancelled: false,
                left_out: Vec::new(),
            }
        );
        let said = RESULT_PROSE.replace(
            "You have exhausted your quota on this model.",
            DISABLED_MESSAGE,
        );
        assert_eq!(
            classify(said.as_bytes()),
            Signal::SessionId(CONVERSATION.to_owned())
        );
        let streamed = format!(
            r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"content":{{"text":"{DISABLED_MESSAGE}"}}}}}}}}"#
        );
        assert_eq!(classify(streamed.as_bytes()), Signal::Pass);
    }

    #[test]
    fn only_a_successful_result_shows_that_the_account_serves_the_conversation() {
        let bare = format!(r#"{{"conversation_id":"{CONVERSATION}","status":"SUCCESS"}}"#);
        for line in [RESULT_PROSE, &bare] {
            assert!(served(line.as_bytes()), "{line}");
        }
        let init = format!(r#"{{"event":"init","conversation_id":"{CONVERSATION}"}}"#);
        let named = format!(r#""conversation_id":"{CONVERSATION}""#);
        let command = USAGE.replace(r#""conversation_id":"""#, &named);
        assert_ne!(command, USAGE);
        for line in [RESULT_LIMIT, RESULT_DISABLED, USAGE, &command, &init, ""] {
            assert!(!served(line.as_bytes()), "{line}");
        }
    }

    #[test]
    fn only_a_print_run_is_one_shot() {
        for flag in ["-p", "--print=hi", "-prompt"] {
            assert!((ADAPTER.one_shot)(&args(&[flag])), "{flag}");
        }
        let interactive = args(&["--conversation", CONVERSATION]);
        assert!(!(ADAPTER.one_shot)(&interactive));
    }

    #[test]
    fn a_start_names_its_last_conversation() {
        let original = args(&[
            "-p",
            "hi",
            "--conversation",
            "old",
            "-c",
            "--continue=true",
            "-r=older",
            "--output-format",
            "stream-json",
        ]);
        assert!(continues(&original));
        assert_eq!(session_id_arg(&original).as_deref(), Some("older"));
        assert!(!continues(&args(&["-p", "hi"])));
        assert!(moves(&original));
        assert!(!moves(&args(&[
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json"
        ])));
    }

    #[test]
    fn a_caller_keeps_its_gemini_folder_and_loses_its_app_data_folder() {
        let t3 = caller_home(&args(&[
            "acp",
            "--gemini-dir",
            "/p",
            "--app-data-dir",
            "antigravity-acp",
        ]));
        assert!(t3.named);
        assert_eq!(t3.rest, args(&["acp", "--gemini-dir", "/p"]));
        assert_eq!(t3.gemini_dir, Some(PathBuf::from("/p")));
        let flat = caller_home(&args(&["-app_data_dir=x", "-p", "hi", "-gemini_dir=/g"]));
        assert_eq!(flat.rest, args(&["-p", "hi", "-gemini_dir=/g"]));
        assert_eq!(flat.gemini_dir, Some(PathBuf::from("/g")));
        assert!(!caller_home(&args(&["-p", "--gemini-dirt"])).named);

        assert!(!account_free(&args(&["acp", "--gemini-dir", "/p"])));
        assert!(account_free(&args(&[
            "acp",
            "--login",
            "--gemini-dir",
            "/p"
        ])));
        assert!(account_free(&args(&["--help"])));
    }

    #[test]
    fn acp_keeps_its_setup_and_running_prompts_and_reopens_the_session() {
        let line = |text: &str| text.as_bytes().to_vec();
        let keep = |slot: &str, id: &str, opens: Opens| Replay::Keep {
            slot: slot.to_owned(),
            merges: false,
            request_id: id.to_owned(),
            opens,
        };
        assert_eq!(
            replay(&line(
                r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{}}"#
            )),
            keep("initialize", "0", Opens::Nothing)
        );
        assert_eq!(
            replay(&line(
                r#"{"jsonrpc":"2.0","id":"n","method":"session/new","params":{"cwd":"/w"}}"#
            )),
            keep("session", r#""n""#, Opens::Unnamed)
        );
        assert_eq!(
            replay(&line(
                r#"{"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":"s"}}"#
            )),
            keep("session", "2", Opens::Session("s".to_owned()))
        );
        assert_eq!(
            replay(&line(
                r#"{"jsonrpc":"2.0","id":4,"method":"session/set_config_option","params":{"sessionId":"s","configId":"model"}}"#
            )),
            keep(r#"session/set_config_option:"model""#, "4", Opens::Nothing)
        );
        assert_eq!(
            replay(&line(
                r#"{"jsonrpc":"2.0","id":5,"method":"session/prompt","params":{"sessionId":"s"}}"#
            )),
            Replay::Prompt {
                request_id: "5".to_owned(),
                session: Some("s".to_owned()),
            }
        );
        assert_eq!(
            replay(&line(
                r#"{"jsonrpc":"2.0","id":6,"method":"session/list","params":{}}"#
            )),
            Replay::Once {
                request_id: "6".to_owned(),
                opens: Opens::Nothing,
                cancels: None,
                reads: true,
            }
        );
        for (cancel, replayed) in [
            (
                r#"{"jsonrpc":"2.0","method":"$/cancel_request","params":{"requestId":"n"}}"#,
                Replay::Cancel(Cancels::Request(r#""n""#.to_owned())),
            ),
            (
                r#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s"}}"#,
                Replay::Cancel(Cancels::Session("s".to_owned())),
            ),
            (
                r#"{"jsonrpc":"2.0","id":8,"method":"session/close","params":{"sessionId":"s"}}"#,
                Replay::Once {
                    request_id: "8".to_owned(),
                    opens: Opens::Nothing,
                    cancels: Some(Cancels::Session("s".to_owned())),
                    reads: false,
                },
            ),
            (
                r#"{"jsonrpc":"2.0","method":"$/cancel_request","params":{"requestId":null}}"#,
                Replay::No,
            ),
            (
                r#"{"jsonrpc":"2.0","method":"session/cancel","params":{}}"#,
                Replay::No,
            ),
        ] {
            assert_eq!(replay(&line(cancel)), replayed);
        }
        assert_eq!(
            replay(&line(r#"{"jsonrpc":"2.0","id":9,"result":{"outcome":{}}}"#)),
            Replay::Answer {
                id: Some("9".into())
            }
        );

        let reopened = reopen(
            br#"{"jsonrpc":"2.0","id":"n","method":"session/new","params":{"cwd":"/w","mcpServers":[]}}"#,
            CONVERSATION,
        );
        let value: Value = serde_json::from_slice(&reopened).expect("json");
        assert_eq!(value["method"], "session/resume");
        assert_eq!(value["id"], "n");
        assert_eq!(value["params"]["sessionId"], CONVERSATION);
        assert_eq!(value["params"]["cwd"], "/w");
        assert!(reopened.ends_with(b"\n"));
        let init = br#"{"jsonrpc":"2.0","id":0,"method":"initialize"}"#;
        assert_eq!(reopen(init, CONVERSATION), init.to_vec());
    }

    #[test]
    fn a_new_acp_id_replaces_only_the_id_of_the_request() {
        for (line, renamed) in [
            (
                r#"{"id": 9 ,"method":"session/prompt","params":{"id":9,"sessionId":"s"}}"#,
                r#"{"id": 2000000001 ,"method":"session/prompt","params":{"id":9,"sessionId":"s"}}"#,
            ),
            (
                r#"{"jsonrpc":"2.0","id":9,"result":{"stopReason":"end_turn"}}"#,
                r#"{"jsonrpc":"2.0","id":2000000001,"result":{"stopReason":"end_turn"}}"#,
            ),
            (
                r#"{"jsonrpc":"2.0","method":"$/cancel_request","params":{"requestId":9}}"#,
                r#"{"jsonrpc":"2.0","method":"$/cancel_request","params":{"requestId":2000000001}}"#,
            ),
        ] {
            let changed = with_id(line.as_bytes(), &new_id("9", 1)).expect("an id");
            assert_eq!(String::from_utf8(changed).expect("utf-8"), renamed);
        }
        assert_eq!(new_id(r#""9""#, 1), r#""harness-switch-1""#);
        let cancel = br#"{"jsonrpc":"2.0","method":"$/cancel_request","params":{"requestId":"n"}}"#;
        // From the CLI, a cancellation names a question of its own.
        let id = r#""n""#.to_owned();
        let over = false;
        assert_eq!(classify(cancel), Signal::Withdraws { id, over });
    }

    #[test]
    fn an_acp_answer_with_half_a_surrogate_pair_still_has_its_id() {
        let answer = br#"{"jsonrpc":"2.0","id":9,"result":{"text":"\ud800"}}"#;
        let id = Some("9".to_owned());
        assert_eq!(replay(answer), Replay::Answer { id });
        assert_eq!(classify(answer).answers(), Some("9"));
    }

    #[test]
    fn an_acp_question_keeps_its_own_id_apart_from_the_request_it_is_about() {
        let asks = |about: Option<&str>| Signal::Asks {
            id: "9".to_owned(),
            about: about.map(str::to_owned),
        };
        for (question, about) in [
            (
                r#"{"jsonrpc":"2.0","id":9,"method":"elicitation/create","params":{"requestId":"n"}}"#,
                Some(r#""n""#),
            ),
            (
                r#"{"jsonrpc":"2.0","method":"elicitation/create","params":{"requestId":"n"},"id":9}"#,
                Some(r#""n""#),
            ),
            (
                r#"{"jsonrpc":"2.0","id":9,"method":"elicitation/create","params":{"requestId":null}}"#,
                None,
            ),
            (
                r#"{"jsonrpc":"2.0","id":9,"method":"elicitation/create","params":{"sessionId":"s"}}"#,
                None,
            ),
            // The id inside `mcp/message` is a request of another protocol. Half a surrogate pair is no reason to miss
            // a question.
            (
                r#"{"jsonrpc":"2.0","id":9,"method":"mcp/message","params":{"requestId":"n","text":"\ud800"}}"#,
                None,
            ),
        ] {
            assert_eq!(classify(question.as_bytes()), asks(about), "{question}");
        }
        let form = br#"{"id":9,"method":"elicitation/create","params":{"requestId":9,"_meta":{"requestId":9}}}"#;
        assert_eq!(with_about(form, "9"), None);
        assert_eq!(
            with_about(form, "7").as_deref(),
            Some(&br#"{"id":9,"method":"elicitation/create","params":{"requestId":7,"_meta":{"requestId":9}}}"#[..])
        );
    }

    #[test]
    fn acp_answers_name_their_request_and_the_quota_error_is_a_limit() {
        let response = |id: &str, session: Option<&str>, refused, ends_turn| Signal::Response {
            id: id.to_owned(),
            session: session.map(str::to_owned),
            refused,
            unauthenticated: false,
            ends_turn,
            cancelled: false,
            left_out: Vec::new(),
        };
        assert_eq!(
            classify(
                format!(
                    r#"{{"jsonrpc":"2.0","result":{{"sessionId":"{CONVERSATION}"}},"id":"n"}}"#
                )
                .as_bytes()
            ),
            response(r#""n""#, Some(CONVERSATION), false, false)
        );
        assert_eq!(
            classify(br#"{"jsonrpc":"2.0","result":{"stopReason":"end_turn"},"id":3}"#),
            response("3", None, false, true)
        );
        let stopped = |reason: &str| {
            let line =
                format!(r#"{{"jsonrpc":"2.0","id":3,"result":{{"stopReason":"{reason}"}}}}"#);
            let signal = classify(line.as_bytes());
            (signal.can_answer_prompt(), signal.ends_turn_well())
        };
        for answered in ["end_turn", "max_tokens", "max_turn_requests", "refusal"] {
            assert_eq!(stopped(answered), (true, true), "{answered}");
        }
        assert_eq!(stopped("cancelled"), (true, false));
        assert_eq!(
            classify(
                br#"{"jsonrpc":"2.0","id":3,"error":{"code":-32603,"message":"Internal error","data":"You have exhausted your quota on this model."}}"#
            ),
            Signal::LimitReached {
                resets_at: None,
                session: None,
                request_id: Some("3".to_owned()),
            }
        );
        assert_eq!(
            classify(br#"{"jsonrpc":"2.0","id":3,"error":{"code":-32002,"message":"Session not found"}}"#),
            response("3", None, true, false)
        );
        assert_eq!(
            classify(br#"{"jsonrpc":"2.0","id":3,"result":{},"error":null}"#),
            response("3", None, false, false)
        );
        let prose = br#"{"jsonrpc":"2.0","method":"session/update","params":{"update":{"content":{"text":"You have exhausted your quota on this model."}}}}"#;
        assert_eq!(classify(prose), Signal::Pass);
    }

    #[test]
    fn a_turn_shows_the_work_of_the_model_or_the_error_that_ended_it() {
        let shows = |kind: &str, text: &str| {
            let update = format!(
                r#"{{"sessionUpdate":"{kind}","content":{{"type":"text","text":"{text}"}}}}"#
            );
            let params = format!(r#"{{"sessionId":"{CONVERSATION}","update":{update}}}"#);
            let line =
                format!(r#"{{"jsonrpc":"2.0","method":"session/update","params":{params}}}"#);
            shown(line.as_bytes()).map(|(session, shown)| {
                assert_eq!(session, CONVERSATION);
                shown
            })
        };
        let message = |text: &str| shows("agent_message_chunk", text);
        let quota_failure = Some(Shown::Quota { resets_at: None });
        let quota = format!(r"\n⚠ {LIMIT_MESSAGE}\n");
        assert_eq!(message(&quota), quota_failure);
        // Print mode puts this in front.
        let with_code = format!(r"\n⚠ RESOURCE_EXHAUSTED (code 429): {LIMIT_MESSAGE}\n");
        assert_eq!(message(&with_code), quota_failure);
        assert_eq!(
            message(r"\n⚠ The model was not found.\n"),
            Some(Shown::Failure)
        );
        for text in [
            LIMIT_MESSAGE,
            "Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 162h18m42s.",
            &format!("⚠ {LIMIT_MESSAGE}"),
            &format!(r"⚠ {LIMIT_MESSAGE}\n"),
            &format!(r"\n⚠ {LIMIT_MESSAGE}"),
            &format!(r"So:\n⚠ {LIMIT_MESSAGE}\n"),
            r"\n⚠\n",
            r"\ud800",
            "",
        ] {
            assert_eq!(message(text), Some(Shown::Work), "{text}");
        }
        for kind in [
            "agent_thought_chunk",
            "tool_call",
            "tool_call_update",
            "plan",
        ] {
            assert_eq!(shows(kind, &quota), Some(Shown::Work), "{kind}");
        }
        for kind in ["user_message_chunk", "usage_update", "session_info_update"] {
            assert_eq!(shows(kind, "x"), None, "{kind}");
        }
        assert_eq!(shown(br#"{"jsonrpc":"2.0","result":{},"id":3}"#), None);
        assert_eq!(shown(br#"{"method":"session/update"}"#), None);
    }

    #[test]
    fn only_json_output_is_supervised() {
        assert!(supervise(&args(&["usage", "--json"])));
        assert!(supervise(&args(&[
            "-p",
            "hi",
            "--output-format",
            "stream-json"
        ])));
        assert!(supervise(&args(&["-p", "hi", "--output-format=json"])));
        assert!(!supervise(&args(&["-p", "hi"])));
        assert!(supervise(&args(&["acp", "--gemini-dir", "/p"])));
        assert!(!supervise(&args(&["-p", "hi", "--json-schema", "{}"])));
    }

    #[cfg(unix)]
    #[test]
    fn homes_are_reached_from_the_gemini_folder() {
        let from = Path::new("/home/u/.gemini");
        assert_eq!(
            relative_path(
                from,
                Path::new("/home/u/.local/share/hs/accounts/antigravity/work")
            ),
            Some(PathBuf::from(
                "../.local/share/hs/accounts/antigravity/work"
            ))
        );
        assert_eq!(
            relative_path(from, Path::new("/home/u/.gemini/x")),
            Some(PathBuf::from("x"))
        );
        assert_eq!(relative_path(from, Path::new("relative/x")), None);
    }

    #[test]
    fn the_default_home_runs_untouched() {
        let home = default_home().expect("a home directory");
        let mut command = Command::new("agy");
        point_at_home(&mut command, &home, &[]).expect("default home");
        assert_eq!(command.get_args().count(), 0);
        assert_eq!(command.get_envs().count(), 0);
    }

    #[test]
    fn usage_json_shows_the_pool_and_keeps_a_bucket_the_pool_has_no_reading_of() {
        let early = FAR_RESET - 5 * 3600;
        let pool = || crate::rewrite::View {
            pool: crate::usage::Pool {
                windows: [
                    ("five_hour".to_owned(), Window::new(0.66, early)),
                    ("seven_day".to_owned(), Window::new(0.61, FAR_WEEK)),
                ]
                .into(),
                all_out_until: None,
            },
            own: Default::default(),
            alone: false,
            model: None,
            now: 0,
        };
        let rewritten = rewrite(USAGE.as_bytes(), &pool).expect("changed");
        let expected = USAGE.replace(
            r#""window":"5h","remaining_fraction":0.58,"reset_time":"2100-01-01T00:00:00Z""#,
            r#""window":"5h","remaining_fraction":0.34,"reset_time":"2099-12-31T19:00:00Z""#,
        );
        assert_eq!(String::from_utf8(rewritten).expect("utf-8"), expected);
        assert_eq!(rewrite(RESULT_LIMIT.as_bytes(), &pool), None);
    }

    #[cfg(not(windows))]
    #[test]
    fn only_the_log_tells_a_signed_out_account_from_one_that_is_offline() {
        const LOADED: &str = "I1223 17:55:32.308800     353 keyring.go:60] keyringAuth: loaded token, expiry=2020-01-01 00:00:00 +0000 UTC expired=true\n";
        const ASKS: &str = "Error: Please sign in to view account usage. Launch the CLI without arguments to sign in.\n";
        let refused = |why: &str| {
            format!(
                "{LOADED}I1223 17:55:32.998481     326 keyring.go:73] keyringAuth: saved token invalid: oauth2: {why}\n{ASKS}"
            )
        };
        let offline = format!(
            "{LOADED}W1223 17:55:32.309247     353 keyring.go:71] keyringAuth: token validation failed due to network error (token may still be valid): Post: connection refused\n{ASKS}"
        );
        for (stderr, expected) in [
            (ASKS.to_owned(), SignIn::Gone),
            (
                refused(r#""invalid_grant" "Token has been expired or revoked.""#),
                SignIn::Gone,
            ),
            (refused(r#""backend""#), SignIn::Unknown),
            (offline, SignIn::Unknown),
            (
                format!(
                    "W1223 18:07:45.864839     342 keyring.go:56] keyringAuth: failed to get oauth params: unknown auth method: \n{ASKS}"
                ),
                SignIn::Unknown,
            ),
            (
                "Error: Request had invalid authentication credentials.\n".to_owned(),
                SignIn::Unknown,
            ),
            (String::new(), SignIn::Unknown),
        ] {
            let output = Output {
                stderr: stderr.clone().into_bytes(),
                ..Output::default()
            };
            assert_eq!(sign_in(&output), Some(expected), "{stderr}");
        }
    }

    /// `agy` 1.6.3 printed both. The second is for a model that the account has, while the list of its models failed.
    #[test]
    fn a_model_is_refused_only_by_a_list_of_the_accounts_own() {
        let refusal = r#"{"conversation_id":"","status":"ERROR","response":"","error":"invalid model selection (--model \"gemini-4-neon-low\" --effort \"\"): model gemini-4-neon-low is not recognized as a known model or custom model in settings\nAvailable models:\n  Gemini Helium (Low)","num_turns":0}"#;
        let refused = Signal::ModelRefused {
            model: "gemini-4-neon-low".to_owned(),
        };
        assert_eq!(classify(refusal.as_bytes()), refused);
        let stream = format!(r#"{{"event":"result","result":{refusal}}}"#);
        assert_eq!(classify(stream.as_bytes()), refused);
        let listless = refusal.replace(r"\nAvailable models:\n  Gemini Helium (Low)", "");
        assert_eq!(classify(listless.as_bytes()), Signal::Pass);
    }
}
