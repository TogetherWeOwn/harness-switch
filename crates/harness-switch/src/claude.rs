use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

use serde::Deserialize;

use crate::adapter::{Adapter, HomeVia, Replay, Signal, Switching};
use crate::usage::{UsageUpdate, Window};

pub static ADAPTER: Adapter = Adapter {
    name: "claude",
    program: "claude",
    home: HomeVia::Env("CLAUDE_CONFIG_DIR"),
    route_env: &[
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_API_KEY",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
    ],
    default_home,
    shared_dirs: &["projects"],
    // Checked against `claude --help`: 2.1.x has the `auth` command with a `login` subcommand.
    login_args: &["auth", "login"],
    account_free,
    supervise,
    classify,
    switching: Some(Switching {
        session_id_arg,
        continues,
        resume_args,
        continue_line,
        replay,
    }),
    usage_args: None,
};

/// T3 Code reads the update channel from the caller's own config folder, so `update` must run with that folder too.
fn account_free(args: &[OsString]) -> bool {
    matches!(
        args.first().and_then(|arg| arg.to_str()),
        Some("update" | "upgrade" | "--version" | "-v")
    )
}

/// Where the CLI keeps its state when `CLAUDE_CONFIG_DIR` is unset.
fn default_home() -> Option<PathBuf> {
    match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(dir) if !dir.is_empty() => Some(PathBuf::from(dir)),
        _ => std::env::home_dir().map(|home| home.join(".claude")),
    }
}

fn flag_value<'a>(args: &'a [OsString], flag: &str) -> Option<&'a OsStr> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let Some(arg) = arg.to_str() else {
            continue;
        };
        if arg == flag {
            return iter.next().map(OsString::as_os_str);
        }
        if let Some(value) = arg
            .strip_prefix(flag)
            .and_then(|rest| rest.strip_prefix('='))
        {
            return Some(OsStr::new(value));
        }
    }
    None
}

fn supervise(args: &[OsString]) -> bool {
    let is_stream_json = |flag| flag_value(args, flag) == Some(OsStr::new("stream-json"));
    is_stream_json("--output-format") && is_stream_json("--input-format")
}

/// Splits the session-selecting flags out of `args`. `--resume` also takes search text, so only a UUID counts as a session id.
fn strip_session_flags(args: &[OsString]) -> (Vec<OsString>, Option<String>) {
    let mut rest = Vec::with_capacity(args.len());
    let mut session = None;
    let mut remember = |value: &str| {
        if crate::sessions::is_session_id(value) {
            session = Some(value.to_owned());
        }
    };
    let mut iter = args.iter().peekable();
    while let Some(arg) = iter.next() {
        let Some(text) = arg.to_str() else {
            rest.push(arg.clone());
            continue;
        };
        match text {
            "--continue" | "-c" | "--fork-session" => {}
            "--session-id" | "--resume" | "-r" => {
                let value = iter.next_if(|next| !next.to_str().is_some_and(|n| n.starts_with('-')));
                if let Some(value) = value.and_then(|v| v.to_str()) {
                    remember(value);
                }
            }
            _ => match text
                .strip_prefix("--session-id=")
                .or_else(|| text.strip_prefix("--resume="))
            {
                Some(value) => remember(value),
                None => rest.push(arg.clone()),
            },
        }
    }
    (rest, session)
}

fn continues(args: &[OsString]) -> bool {
    const FLAGS: [&str; 6] = [
        "--continue",
        "--resume",
        "--fork-session",
        "--from-pr",
        "--teleport",
        "-r",
    ];
    args.iter().filter_map(|arg| arg.to_str()).any(|arg| {
        arg == "-c"
            || FLAGS.iter().any(|flag| {
                arg == *flag
                    || arg
                        .strip_prefix(flag)
                        .is_some_and(|rest| rest.starts_with('='))
            })
    })
}

fn session_id_arg(args: &[OsString]) -> Option<String> {
    strip_session_flags(args).1
}

fn resume_args(args: &[OsString], session_id: &str) -> Vec<OsString> {
    let mut resumed = strip_session_flags(args).0;
    resumed.push("--resume".into());
    resumed.push(session_id.into());
    resumed
}

fn continue_line(session_id: &str) -> Vec<u8> {
    let message = serde_json::json!({
        "type": "user",
        "message": { "role": "user", "content": "continue" },
        "parent_tool_use_id": null,
        "session_id": session_id,
    });
    let mut line = message.to_string().into_bytes();
    line.push(b'\n');
    line
}

const REPLAY_SUBTYPES: [&str; 4] = [
    "initialize",
    "set_model",
    "set_permission_mode",
    "set_max_thinking_tokens",
];

#[derive(Deserialize)]
struct ControlRequestLine {
    r#type: String,
    request_id: Option<String>,
    request: Option<ControlRequestBody>,
}

#[derive(Deserialize)]
struct ControlRequestBody {
    subtype: String,
}

fn replay(line: &[u8]) -> Replay {
    if !contains(line, b"control_request") {
        return Replay::No;
    }
    let Ok(parsed) = serde_json::from_slice::<ControlRequestLine>(line) else {
        return Replay::No;
    };
    let (Some(request_id), Some(body)) = (parsed.request_id, parsed.request) else {
        return Replay::No;
    };
    let slot = REPLAY_SUBTYPES
        .iter()
        .find(|&&subtype| subtype == body.subtype);
    match (parsed.r#type.as_str(), slot) {
        ("control_request", Some(&slot)) => Replay::Keep { slot, request_id },
        _ => Replay::No,
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

#[derive(Deserialize)]
struct StdoutLine {
    r#type: String,
    subtype: Option<String>,
    session_id: Option<String>,
    rate_limit_info: Option<RateLimitInfo>,
    api_error: Option<String>,
    api_error_params: Option<ApiErrorParams>,
    response: Option<ControlResponseBody>,
}

#[derive(Deserialize)]
struct ApiErrorParams {
    rate_limit_info: Option<RateLimitInfo>,
}

#[derive(Deserialize)]
struct ControlResponseBody {
    request_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RateLimitInfo {
    status: Option<String>,
    resets_at: Option<i64>,
    rate_limit_type: Option<String>,
    utilization: Option<f64>,
    #[serde(default)]
    unified_windows: BTreeMap<String, WindowInfo>,
}

#[derive(Deserialize)]
struct WindowInfo {
    utilization: Option<f64>,
    #[serde(rename = "resetsAt")]
    resets_at: Option<i64>,
    status: Option<String>,
}

fn is_rejected(status: &Option<String>) -> bool {
    status.as_deref() == Some("rejected")
}

fn window_of(utilization: Option<f64>, resets_at: Option<i64>, rejected: bool) -> Option<Window> {
    let resets_at = resets_at?;
    let used = utilization.or(rejected.then_some(1.0))?;
    Some(Window {
        used: used.clamp(0.0, 1.0),
        resets_at,
    })
}

impl RateLimitInfo {
    fn windows(&self) -> BTreeMap<String, Window> {
        let mut windows: BTreeMap<String, Window> = self
            .unified_windows
            .iter()
            .filter_map(|(name, info)| {
                let window =
                    window_of(info.utilization, info.resets_at, is_rejected(&info.status))?;
                Some((name.clone(), window))
            })
            .collect();
        if windows.is_empty()
            && let Some(name) = &self.rate_limit_type
            && let Some(window) =
                window_of(self.utilization, self.resets_at, is_rejected(&self.status))
        {
            windows.insert(name.clone(), window);
        }
        windows
    }

    fn blocked_until(&self) -> Option<i64> {
        self.resets_at.or_else(|| {
            self.unified_windows
                .values()
                .filter(|info| is_rejected(&info.status))
                .filter_map(|info| info.resets_at)
                .max()
        })
    }
}

const PARSE_MARKERS: [&[u8]; 4] = [
    b"rate_limit",
    b"usage_limit_reached",
    br#""subtype":"init""#,
    b"control_response",
];

fn classify(line: &[u8]) -> Signal {
    // A JSON string never holds an unescaped quote, so only a real result line starts like this.
    if line.starts_with(br#"{"type":"result""#) {
        return Signal::TurnEnd;
    }
    if !PARSE_MARKERS.iter().any(|marker| contains(line, marker)) {
        return Signal::Pass;
    }
    let Ok(parsed) = serde_json::from_slice::<StdoutLine>(line) else {
        return Signal::Pass;
    };
    match parsed.r#type.as_str() {
        "rate_limit_event" => parsed
            .rate_limit_info
            .map_or(Signal::Pass, |info| classify_rate_limit(&info)),
        "assistant" if parsed.api_error.as_deref() == Some("usage_limit_reached") => {
            Signal::LimitReached {
                resets_at: parsed
                    .api_error_params
                    .and_then(|params| params.rate_limit_info)
                    .and_then(|info| info.blocked_until()),
            }
        }
        "system" if parsed.subtype.as_deref() == Some("init") => {
            parsed.session_id.map_or(Signal::Pass, Signal::SessionId)
        }
        "control_response" => parsed
            .response
            .and_then(|response| response.request_id)
            .map_or(Signal::Pass, Signal::ReplayResponse),
        _ => Signal::Pass,
    }
}

fn classify_rate_limit(info: &RateLimitInfo) -> Signal {
    let windows = info.windows();
    if is_rejected(&info.status) {
        return Signal::Rejected(UsageUpdate {
            windows,
            blocked_until: info.blocked_until(),
        });
    }
    if windows.is_empty() {
        return Signal::Pass;
    }
    Signal::Usage(UsageUpdate {
        windows,
        blocked_until: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const WARNING: &str = include_str!("../tests/fixtures/rate_limit_warning.json");
    const BOTH_WINDOWS: &str = include_str!("../tests/fixtures/rate_limit_both_windows.json");
    const REJECTED: &str = include_str!("../tests/fixtures/rate_limit_rejected.json");
    const ASSISTANT_LIMIT: &str = include_str!("../tests/fixtures/assistant_limit.json");
    const RESULT_LIMIT: &str = include_str!("../tests/fixtures/result_limit.json");
    const INITIALIZE_REQUEST: &str = include_str!("../tests/fixtures/initialize_request.json");
    const INITIALIZE_RESPONSE: &str = include_str!("../tests/fixtures/initialize_response.json");
    const SYSTEM_INIT: &str = include_str!("../tests/fixtures/system_init.json");
    const ASSISTANT_TEXT: &str = include_str!("../tests/fixtures/assistant_text.json");

    const SESSION: &str = "0b8f6a52-3d7e-4a19-8c24-6f1e9d7b5a30";

    fn args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    fn strings(items: &[OsString]) -> Vec<&str> {
        items.iter().filter_map(|item| item.to_str()).collect()
    }

    fn window(used: f64, resets_at: i64) -> Window {
        Window { used, resets_at }
    }

    #[test]
    fn seven_day_warning_is_a_usage_update() {
        let expected = UsageUpdate {
            windows: [("seven_day".to_owned(), window(0.79, 1_797_069_600))].into(),
            blocked_until: None,
        };
        assert_eq!(classify(WARNING.as_bytes()), Signal::Usage(expected));
    }

    #[test]
    fn both_windows_are_reported_separately() {
        let expected = UsageUpdate {
            windows: [
                ("five_hour".to_owned(), window(0.0, 1_796_706_000)),
                ("seven_day".to_owned(), window(0.0, 1_797_220_800)),
            ]
            .into(),
            blocked_until: None,
        };
        assert_eq!(classify(BOTH_WINDOWS.as_bytes()), Signal::Usage(expected));
    }

    #[test]
    fn rejected_event_blocks_until_the_reset_time() {
        let expected = UsageUpdate {
            windows: [("seven_day".to_owned(), window(1.0, 1_796_968_800))].into(),
            blocked_until: Some(1_796_968_800),
        };
        assert_eq!(classify(REJECTED.as_bytes()), Signal::Rejected(expected));
    }

    #[test]
    fn limit_error_carries_the_reset_time() {
        assert_eq!(
            classify(ASSISTANT_LIMIT.as_bytes()),
            Signal::LimitReached {
                resets_at: Some(1_796_968_800)
            }
        );
    }

    #[test]
    fn a_result_line_ends_the_turn() {
        assert_eq!(classify(RESULT_LIMIT.as_bytes()), Signal::TurnEnd);
    }

    #[test]
    fn init_line_yields_the_session_id() {
        assert_eq!(
            classify(SYSTEM_INIT.as_bytes()),
            Signal::SessionId(SESSION.to_owned())
        );
    }

    #[test]
    fn control_response_yields_its_request_id() {
        assert_eq!(
            classify(INITIALIZE_RESPONSE.as_bytes()),
            Signal::ReplayResponse("zm3zhbwdpx".to_owned())
        );
    }

    #[test]
    fn prose_that_mentions_the_limit_words_is_not_a_limit() {
        assert_eq!(classify(ASSISTANT_TEXT.as_bytes()), Signal::Pass);
    }

    #[test]
    fn unrelated_and_malformed_lines_pass() {
        assert_eq!(
            classify(br#"{"type":"user","content":"{\"type\":\"result\"}"}"#),
            Signal::Pass
        );
        assert_eq!(classify(b"rate_limit but not json"), Signal::Pass);
        assert_eq!(classify(b""), Signal::Pass);
    }

    #[test]
    fn rejected_event_without_unified_windows_still_blocks() {
        let line = br#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":50,"rateLimitType":"five_hour"}}"#;
        let expected = UsageUpdate {
            windows: [("five_hour".to_owned(), window(1.0, 50))].into(),
            blocked_until: Some(50),
        };
        assert_eq!(classify(line), Signal::Rejected(expected));
    }

    #[test]
    fn replay_keeps_the_setup_requests_and_ignores_the_rest() {
        assert_eq!(
            replay(INITIALIZE_REQUEST.as_bytes()),
            Replay::Keep {
                slot: "initialize",
                request_id: "zm3zhbwdpx".to_owned()
            }
        );
        let set_model = br#"{"type":"control_request","request_id":"r2","request":{"subtype":"set_model","model":"x"}}"#;
        assert_eq!(
            replay(set_model),
            Replay::Keep {
                slot: "set_model",
                request_id: "r2".to_owned()
            }
        );
        let interrupt =
            br#"{"type":"control_request","request_id":"r3","request":{"subtype":"interrupt"}}"#;
        assert_eq!(replay(interrupt), Replay::No);
        let user = br#"{"type":"user","message":{"role":"user","content":"control_request"}}"#;
        assert_eq!(replay(user), Replay::No);
    }

    #[test]
    fn supervises_only_stream_json_in_and_out() {
        let both = args(&[
            "--output-format",
            "stream-json",
            "--verbose",
            "--input-format=stream-json",
        ]);
        assert!(supervise(&both));
        assert!(!supervise(&args(&["--output-format", "stream-json"])));
        assert!(!supervise(&args(&["-p", "hello"])));
        assert!(!supervise(&args(&[])));
    }

    #[test]
    fn resume_args_drops_session_flags_in_every_form_and_appends_resume() {
        let original = args(&[
            "--output-format",
            "stream-json",
            &format!("--session-id={SESSION}"),
            "--model",
            "opus",
            "--continue",
            "-c",
            "--fork-session",
            "--session-id",
            SESSION,
            "--resume",
            SESSION,
            &format!("--resume={SESSION}"),
        ]);
        let resumed = resume_args(&original, "new-session");
        assert_eq!(
            strings(&resumed),
            [
                "--output-format",
                "stream-json",
                "--model",
                "opus",
                "--resume",
                "new-session"
            ]
        );
    }

    #[test]
    fn resume_flag_without_a_value_does_not_eat_the_next_flag() {
        let resumed = resume_args(&args(&["--resume", "--verbose"]), "s");
        assert_eq!(strings(&resumed), ["--verbose", "--resume", "s"]);
    }

    #[test]
    fn session_id_comes_from_either_flag_form() {
        assert_eq!(
            session_id_arg(&args(&[&format!("--session-id={SESSION}")])).as_deref(),
            Some(SESSION)
        );
        assert_eq!(
            session_id_arg(&args(&["--resume", SESSION])).as_deref(),
            Some(SESSION)
        );
        assert_eq!(session_id_arg(&args(&["--resume", "fix the build"])), None);
        assert_eq!(session_id_arg(&args(&["-p", "hi"])), None);
    }

    #[test]
    fn continue_line_is_a_user_message_for_the_session() {
        let line = continue_line(SESSION);
        assert_eq!(line.last(), Some(&b'\n'));
        let parsed: serde_json::Value = serde_json::from_slice(&line).expect("json");
        assert_eq!(parsed["type"], "user");
        assert_eq!(parsed["message"]["role"], "user");
        assert_eq!(parsed["message"]["content"], "continue");
        assert_eq!(parsed["session_id"], SESSION);
    }
}
