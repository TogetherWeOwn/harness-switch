//! The Antigravity CLI (`agy`) adapter. Every account shares `conversations` and `brain`, so when an account runs out
//! of quota, the conversation reruns on the next account with `--conversation <id>`.
//!
//! `agy` has no documented way to use another home folder. Until google-antigravity/antigravity-cli#155 ships one,
//! [`point_at_home`] uses the undocumented `--app_data_dir` flag, and checks before every start that `agy` still
//! honors it. When #155 ships, that function is the one place to change.
//!
//! Shapes come from `agy` 1.5.27's own output: `agy usage --json` (one JSON object, quota under
//! `command.data.groups[].buckets[]` with `remaining_fraction` 0..1 and `reset_time` RFC 3339 UTC), and the
//! `-p --output-format stream-json` result line (`{"event":"result","result":{"status":"ERROR","error":…}}`).
//! The quota message is the CLI's own text ("You have exhausted your quota on this model.").

use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use serde_json::Value;

use crate::adapter::{Adapter, HomeVia, Replay, Signal, Switching};
use crate::rewrite::{LazyView, Line, field, items, string_field};
use crate::usage::{UsageUpdate, Window};
use crate::{clock, proc};

pub static ADAPTER: Adapter = Adapter {
    name: "antigravity",
    program: "agy",
    home: HomeVia::Custom(point_at_home),
    // Documented in the agy changelog: an API key or Application Default Credentials replace the account's sign-in.
    route_env: &["GEMINI_API_KEY", "AGY_ADC_AUTH"],
    default_home,
    shared_dirs: &["conversations", "brain"],
    // `agy usage` answers "Launch the CLI without arguments to sign in".
    login_args: &[],
    account_free,
    supervise,
    classify,
    rewrite,
    switching: Some(Switching {
        moves,
        session_id_arg,
        continues,
        resume_args,
        continue_line,
        replay,
    }),
    usage_args: Some(&["usage", "--json"]),
};

fn gemini_root() -> Option<PathBuf> {
    std::env::home_dir().map(|home| home.join(".gemini"))
}

/// Where `agy` keeps its state when it is not told otherwise.
fn default_home() -> Option<PathBuf> {
    gemini_root().map(|root| root.join("antigravity-cli"))
}

/// Flags with which a caller picks agy's home itself, as T3 Code does for `agy acp`. Such a start is the caller's own.
/// agy parses flags Go-style, so each also works with a single dash.
const HOME_FLAGS: [&str; 4] = ["gemini-dir", "gemini_dir", "app-data-dir", "app_data_dir"];

fn account_free(args: &[OsString]) -> bool {
    let names_its_home = args.iter().filter_map(|arg| arg.to_str()).any(|arg| {
        let Some(name) = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-')) else {
            return false;
        };
        let name = name.split_once('=').map_or(name, |(name, _)| name);
        HOME_FLAGS.contains(&name)
    });
    names_its_home
        || matches!(
            args.first().and_then(|arg| arg.to_str()),
            Some("--version" | "update" | "changelog" | "help" | "--help" | "-h")
        )
}

/// `--app_data_dir` must be relative: `agy` resolves it against `~/.gemini`.
fn app_data_dir_flag(home: &Path) -> Result<OsString, String> {
    let relative = gemini_root()
        .zip(std::path::absolute(home).ok())
        .and_then(|(root, home)| relative_path(&root, &home))
        .ok_or_else(|| {
            format!(
                "cannot reach {} from agy's ~/.gemini folder; keep Antigravity accounts on the same drive",
                home.display()
            )
        })?;
    let mut flag = OsString::from("--app_data_dir=");
    flag.push(relative);
    Ok(flag)
}

/// `to` relative to `from`, for two absolute paths on the same root (the same drive on Windows).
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

/// Points `agy` at an account home. The default home runs untouched, so `agy`'s own default sign-in stays as it is.
///
/// Every other home gets the undocumented `--app_data_dir` (until google-antigravity/antigravity-cli#155) and a
/// disabled session bus: `agy` then keeps the sign-in in a file inside that home instead of the one system
/// keyring entry it shares across folders (google-antigravity/antigravity-cli#1610).
fn point_at_home(command: &mut Command, home: &Path) -> Result<(), String> {
    let canonical =
        |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if default_home().is_some_and(|default| canonical(&default) == canonical(home)) {
        return Ok(());
    }
    keyring_is_per_home()?;
    let flag = app_data_dir_flag(home)?;
    override_still_works(command.get_program())?;
    command
        .arg(flag)
        .env("DBUS_SESSION_BUS_ADDRESS", "disabled:");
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
const PROBE_WAIT: Duration = Duration::from_secs(10);

/// Plants a conversation in a scratch folder and asks `agy` (offline) to list that folder's conversations. If it
/// lists another folder's instead, `--app_data_dir` stopped working and an account could run on the wrong sign-in.
fn override_still_works(program: &OsStr) -> Result<(), String> {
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
                     harness-switch needs a per-account home (google-antigravity/antigravity-cli#155)"
                        .to_owned(),
                ),
                Err(error) => Err(format!("cannot check agy's per-account home: {error}")),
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
        .arg(app_data_dir_flag(probe)?)
        .args(["conversations", "list"])
        .env("DBUS_SESSION_BUS_ADDRESS", "disabled:");
    let stdout = proc::stdout_within(&mut command, PROBE_WAIT).ok_or_else(|| {
        format!(
            "{} conversations list did not answer",
            Path::new(program).display()
        )
    })?;
    Ok(String::from_utf8_lossy(&stdout).contains(PROBE_CONVERSATION))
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

/// JSON output (print mode, and `agy usage --json`) is piped and read. Every other mode keeps its stdio untouched.
fn supervise(args: &[OsString]) -> bool {
    args.iter().any(|arg| arg == "--json")
        || matches!(
            flag_value(args, "--output-format"),
            Some("json" | "stream-json")
        )
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

const LIMIT_MESSAGE: &str = "You have exhausted your quota on this model.";
const PARSE_MARKERS: [&[u8]; 2] = [b"remaining_fraction", LIMIT_MESSAGE.as_bytes()];
/// Lines that name the conversation: stream-json's first and last events, and the bare json result.
const SESSION_PREFIXES: [&[u8]; 3] = [
    br#"{"event":"init""#,
    br#"{"event":"result""#,
    br#"{"conversation_id""#,
];

fn conversation(value: &Value) -> Option<String> {
    value["conversation_id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

fn classify(line: &[u8]) -> Signal {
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
    let limited = result["status"] == "ERROR"
        && result["error"]
            .as_str()
            .is_some_and(|error| error.contains(LIMIT_MESSAGE));
    if limited {
        return Signal::LimitReached {
            resets_at: None,
            session: conversation(result),
        };
    }
    conversation(result)
        .or_else(|| conversation(&value))
        .map_or(Signal::Pass, Signal::SessionId)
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

/// The arguments without any flag that picks a conversation, and the conversation id one of them named.
fn strip_conversation_flags(args: &[OsString]) -> (Vec<OsString>, Option<String>) {
    let mut rest = Vec::new();
    let mut session = None;
    let mut iter = args.iter().peekable();
    while let Some(arg) = iter.next() {
        match arg.to_str().and_then(flag_name) {
            Some((name, value)) if CONVERSATION_FLAGS.contains(&name) => {
                let value = value.map(str::to_owned).or_else(|| {
                    iter.next_if(|next| !next.to_str().is_some_and(|n| n.starts_with('-')))
                        .and_then(|next| next.to_str())
                        .map(str::to_owned)
                });
                session = value.or(session);
            }
            Some((name, _)) if CONTINUE_FLAGS.contains(&name) => {}
            _ => rest.push(arg.clone()),
        }
    }
    (rest, session)
}

fn session_id_arg(args: &[OsString]) -> Option<String> {
    strip_conversation_flags(args).1
}

fn continues(args: &[OsString]) -> bool {
    args.iter()
        .filter_map(|arg| arg.to_str().and_then(flag_name))
        .any(|(name, _)| CONVERSATION_FLAGS.contains(&name) || CONTINUE_FLAGS.contains(&name))
}

/// The same start, prompt included, on the stopped conversation: the turn that hit the limit runs again.
fn resume_args(args: &[OsString], session_id: &str) -> Vec<OsString> {
    let mut resumed = strip_conversation_flags(args).0;
    resumed.push("--conversation".into());
    resumed.push(session_id.into());
    resumed
}

/// A prompt given as an argument reruns with the resumed start. With `--input-format stream-json` the host sends its
/// turns on stdin, and which one the limit stopped is unknown, so that start is only observed.
fn moves(args: &[OsString]) -> bool {
    flag_value(args, "--input-format") != Some("stream-json")
}

/// The prompt is an argument of the resumed start, so nothing more is sent.
fn continue_line(_session_id: &str) -> Vec<u8> {
    Vec::new()
}

fn replay(_line: &[u8]) -> Replay {
    Replay::No
}

/// The window a Gemini bucket counts toward, which gates `agy`'s default models. Other buckets are not ranked on.
fn gemini_window(id: Option<&str>, window: Option<&str>) -> Option<&'static str> {
    if !id.is_some_and(|id| id.starts_with("gemini-")) {
        return None;
    }
    match window? {
        "5h" => Some("five_hour"),
        "weekly" => Some("seven_day"),
        _ => None,
    }
}

/// `agy usage --json` shows the pool in its Gemini buckets. agy's quota message names no reset time, so this is
/// where the soonest reset shows when every account is out.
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
        let name = gemini_window(
            string_field(bucket, "id").as_deref(),
            string_field(bucket, "window").as_deref(),
        );
        let Some(pooled) = name.and_then(|name| view.pool.windows.get(name)) else {
            continue;
        };
        line.set_fraction(field(bucket, "remaining_fraction"), 1.0 - pooled.used);
        line.set_string(
            field(bucket, "reset_time"),
            &clock::rfc3339(pooled.resets_at),
            |old| clock::parse_rfc3339_utc(old) == Some(pooled.resets_at),
        );
    }
    line.finish()
}

/// The Gemini buckets, which gate `agy`'s default models, as `five_hour` and `seven_day`.
fn usage_signal(groups: &Value) -> Signal {
    let buckets = groups
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|group| group["buckets"].as_array())
        .flatten()
        .filter(|bucket| bucket["disabled"] != true);
    let mut windows = std::collections::BTreeMap::<String, Window>::new();
    for bucket in buckets {
        let Some(name) = gemini_window(bucket["id"].as_str(), bucket["window"].as_str()) else {
            continue;
        };
        let (Some(remaining), Some(resets_at)) = (
            bucket["remaining_fraction"].as_f64(),
            bucket["reset_time"]
                .as_str()
                .and_then(clock::parse_rfc3339_utc),
        ) else {
            continue;
        };
        let window = Window {
            used: (1.0 - remaining).clamp(0.0, 1.0),
            resets_at,
        };
        // Two buckets on one window: the fuller one limits the account.
        let fuller = windows.get(name).is_none_or(|seen| window.used > seen.used);
        if fuller {
            windows.insert(name.to_owned(), window);
        }
    }
    let spent = windows.values().any(|window| window.used >= 1.0);
    let update = UsageUpdate {
        windows,
        blocked_until: None,
    };
    if update.windows.is_empty() {
        Signal::Pass
    } else if spent {
        Signal::Rejected(update)
    } else {
        Signal::Usage(update)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const USAGE: &str = include_str!("../tests/fixtures/antigravity_usage.json");
    const RESULT_LIMIT: &str = include_str!("../tests/fixtures/antigravity_result_limit.json");
    const RESULT_PROSE: &str = include_str!("../tests/fixtures/antigravity_result_prose.json");
    const CONVERSATION: &str = "5f4f5ae2-9519-40ca-add4-f76886ed463d";
    const FAR_RESET: i64 = 4_102_444_800;
    const FAR_WEEK: i64 = 4_103_049_600;

    fn args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    fn windows(five_hour: f64, seven_day: f64) -> UsageUpdate {
        UsageUpdate {
            windows: [
                (
                    "five_hour".to_owned(),
                    Window {
                        used: five_hour,
                        resets_at: FAR_RESET,
                    },
                ),
                (
                    "seven_day".to_owned(),
                    Window {
                        used: seven_day,
                        resets_at: FAR_WEEK,
                    },
                ),
            ]
            .into(),
            blocked_until: None,
        }
    }

    fn close(signal: Signal, expected: &UsageUpdate) -> bool {
        let (Signal::Usage(update) | Signal::Rejected(update)) = signal else {
            return false;
        };
        update.windows.len() == expected.windows.len()
            && update.windows.iter().all(|(name, window)| {
                let want = expected.windows[name];
                (window.used - want.used).abs() < 1e-9 && window.resets_at == want.resets_at
            })
    }

    #[test]
    fn usage_json_records_the_gemini_buckets_as_used_fractions() {
        let signal = classify(USAGE.as_bytes());
        assert!(matches!(signal, Signal::Usage(_)), "{signal:?}");
        assert!(close(signal, &windows(0.42, 0.61)));
    }

    #[test]
    fn a_spent_gemini_bucket_is_rejected() {
        let spent = USAGE.replacen(
            r#""remaining_fraction":0.58"#,
            r#""remaining_fraction":0"#,
            1,
        );
        let signal = classify(spent.as_bytes());
        assert!(matches!(signal, Signal::Rejected(_)), "{signal:?}");
        assert!(close(signal, &windows(1.0, 0.61)));
    }

    #[test]
    fn the_quota_error_names_its_conversation_and_prose_about_it_is_not_a_limit() {
        let limit = || Signal::LimitReached {
            resets_at: None,
            session: Some(CONVERSATION.to_owned()),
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
    fn a_resumed_start_keeps_the_prompt_and_names_only_the_stopped_conversation() {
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
        assert_eq!(
            resume_args(&original, CONVERSATION),
            args(&[
                "-p",
                "hi",
                "--output-format",
                "stream-json",
                "--conversation",
                CONVERSATION
            ])
        );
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
    fn a_caller_that_names_agy_home_itself_runs_untouched() {
        assert!(account_free(&args(&[
            "acp",
            "--gemini-dir",
            "/p",
            "--app-data-dir",
            "antigravity-acp"
        ])));
        assert!(account_free(&args(&["--app_data_dir=x", "-p", "hi"])));
        assert!(account_free(&args(&["-app_data_dir=x", "-p", "hi"])));
        assert!(account_free(&args(&["-p", "hi", "-gemini_dir", "/g"])));
        assert!(account_free(&args(&["--help"])));
        assert!(!account_free(&args(&["acp"])));
        assert!(!account_free(&args(&["-p", "--gemini-dirt"])));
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
        assert!(!supervise(&args(&["acp"])));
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
        point_at_home(&mut command, &home).expect("default home");
        assert_eq!(command.get_args().count(), 0);
        assert_eq!(command.get_envs().count(), 0);
    }

    #[test]
    fn usage_json_shows_the_pool_in_its_gemini_buckets_only() {
        let early = FAR_RESET - 5 * 3600;
        let pool = || crate::rewrite::View {
            pool: crate::usage::Pool {
                windows: [
                    (
                        "five_hour".to_owned(),
                        Window {
                            used: 0.66,
                            resets_at: early,
                        },
                    ),
                    (
                        "seven_day".to_owned(),
                        Window {
                            used: 0.61,
                            resets_at: FAR_WEEK,
                        },
                    ),
                ]
                .into(),
                all_out_until: None,
            },
            own: Default::default(),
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
}
