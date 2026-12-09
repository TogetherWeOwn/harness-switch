//! The Codex adapter. Codex only picks its account at launch: its stream is observed for usage and
//! for the limit error, never switched, because resuming a session on another account is unproven.
//!
//! Wire shapes come from the public `openai/codex` source at commit
//! 97c6e6c4d22fb45d7a84fb2a2a5610c244c639f7:
//! - `codex-rs/app-server-protocol/src/protocol/v2/account.rs`: `AccountRateLimitsUpdatedNotification`,
//!   `RateLimitSnapshot`, `RateLimitWindow` (camelCase, `usedPercent` 0..100, `resetsAt` unix seconds)
//!   and `GetAccountRateLimitsResponse`;
//! - `codex-rs/app-server-protocol/src/protocol/v2/notification.rs` and `thread_data.rs`:
//!   `ErrorNotification` and `TurnError` (`codexErrorInfo`, `willRetry`);
//! - `codex-rs/app-server-protocol/src/protocol/v2/shared.rs`: `CodexErrorInfo::UsageLimitExceeded`,
//!   serialized `usageLimitExceeded`;
//! - `codex-rs/app-server/src/outgoing_message.rs`: the serialized notification used as a fixture;
//! - `codex-rs/exec/src/exec_events.rs`: `ThreadEvent` (`error`, `turn.failed`) for `codex exec --json`,
//!   which carries no usage numbers, only the limit error's message;
//! - `codex-rs/protocol/src/error.rs`: the limit message text and its per-model variant;
//! - `codex-rs/utils/home-dir/src/lib.rs` and `codex-rs/rollout/src/lib.rs`: `CODEX_HOME`,
//!   default `~/.codex`, and the `sessions` directory.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;

use serde::Deserialize;
use serde_json::Value;

use crate::adapter::{Adapter, HomeVia, Signal};
use crate::usage::{UsageUpdate, Window};

pub static ADAPTER: Adapter = Adapter {
    name: "codex",
    program: "codex",
    home: HomeVia::Env("CODEX_HOME"),
    route_env: &["OPENAI_BASE_URL", "OPENAI_API_KEY", "CODEX_API_KEY"],
    default_home,
    shared_dirs: &["sessions"],
    // Checked against `codex login --help`: `codex login` signs in, `status` is its only subcommand.
    login_args: &["login"],
    account_free,
    supervise,
    classify,
    switching: None,
    usage_args: None,
};

fn account_free(args: &[OsString]) -> bool {
    matches!(
        args.first().and_then(|arg| arg.to_str()),
        Some("--version" | "-V")
    )
}

/// Where the CLI keeps its state when `CODEX_HOME` is unset.
fn default_home() -> Option<PathBuf> {
    match std::env::var_os("CODEX_HOME") {
        Some(dir) if !dir.is_empty() => Some(PathBuf::from(dir)),
        _ => std::env::home_dir().map(|home| home.join(".codex")),
    }
}

/// Options that take a separate value, from `codex --help` and `codex exec --help`.
const VALUE_FLAGS: [&str; 27] = [
    "-c",
    "--config",
    "--enable",
    "--disable",
    "--remote",
    "--remote-auth-token-env",
    "--env",
    "-i",
    "--image",
    "-m",
    "--model",
    "--local-provider",
    "-p",
    "--profile",
    "-s",
    "--sandbox",
    "-C",
    "--cd",
    "--add-dir",
    "-a",
    "--ask-for-approval",
    "--thread-source",
    "--cyber-access-program",
    "--output-schema",
    "--color",
    "-o",
    "--output-last-message",
];

/// The subcommand and the arguments after it. Options before it may carry values.
fn subcommand(args: &[OsString]) -> Option<(&str, &[OsString])> {
    let mut at = 0;
    while let Some(arg) = args.get(at) {
        let text = arg.to_str()?;
        if text == "--" {
            return None;
        }
        if !text.starts_with('-') {
            return Some((text, &args[at + 1..]));
        }
        at += if VALUE_FLAGS.contains(&text) { 2 } else { 1 };
    }
    None
}

/// Only the two JSON-lines modes are piped. Every other mode keeps its terminal and stdio untouched.
fn supervise(args: &[OsString]) -> bool {
    match subcommand(args) {
        Some(("app-server", _)) => true,
        Some(("exec" | "e", rest)) => rest.iter().any(|arg| arg == "--json"),
        _ => false,
    }
}

/// The metered bucket that gates ordinary use. Snapshots of other buckets (a single model's cap) say nothing about the account.
const ACCOUNT_BUCKET: &str = "codex";

const LIMIT_MESSAGE_PREFIXES: [&str; 2] = [
    "You\u{2019}ve hit your usage limit",
    "You've hit your usage limit",
];

/// What follows the account-wide limit message's opening words, if `message` is one.
fn after_limit_prefix(message: &str) -> Option<&str> {
    LIMIT_MESSAGE_PREFIXES
        .iter()
        .find_map(|prefix| message.strip_prefix(prefix))
}

/// "You've hit your usage limit for <model>. Switch to another model now" leaves the account usable.
fn is_per_model_limit(message: &str) -> bool {
    after_limit_prefix(message).is_some_and(|rest| rest.starts_with(" for "))
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

const PARSE_MARKERS: [&[u8]; 3] = [b"rateLimits", b"usageLimitExceeded", b"usage limit"];

fn classify(line: &[u8]) -> Signal {
    if !PARSE_MARKERS.iter().any(|marker| contains(line, marker)) {
        return Signal::Pass;
    }
    let Ok(value) = serde_json::from_slice::<Value>(line) else {
        return Signal::Pass;
    };
    match (value["method"].as_str(), value["type"].as_str()) {
        (Some("account/rateLimits/updated"), _) => snapshot_signal(&value["params"]["rateLimits"]),
        (Some("error"), _) if value["params"]["willRetry"] != true => {
            app_server_error(&value["params"]["error"])
        }
        // A response to `account/rateLimits/read` has no method and no type.
        (None, None) => snapshot_signal(&value["result"]["rateLimits"]),
        (None, Some("error")) => exec_error(value["message"].as_str()),
        (None, Some("turn.failed")) => exec_error(value["error"]["message"].as_str()),
        _ => Signal::Pass,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    limit_id: Option<String>,
    primary: Option<WindowInfo>,
    secondary: Option<WindowInfo>,
    rate_limit_reached_type: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WindowInfo {
    used_percent: Option<f64>,
    resets_at: Option<i64>,
}

impl WindowInfo {
    fn window(&self) -> Option<Window> {
        Some(Window {
            used: (self.used_percent? / 100.0).clamp(0.0, 1.0),
            resets_at: self.resets_at?,
        })
    }
}

fn snapshot_signal(snapshot: &Value) -> Signal {
    let Ok(snapshot) = Snapshot::deserialize(snapshot) else {
        return Signal::Pass;
    };
    if snapshot
        .limit_id
        .as_deref()
        .is_some_and(|id| id != ACCOUNT_BUCKET)
    {
        return Signal::Pass;
    }
    let windows: BTreeMap<String, Window> = [
        ("primary", &snapshot.primary),
        ("secondary", &snapshot.secondary),
    ]
    .into_iter()
    .filter_map(|(name, info)| Some((name.to_owned(), info.as_ref()?.window()?)))
    .collect();
    let update = UsageUpdate {
        windows,
        blocked_until: None,
    };
    if snapshot.rate_limit_reached_type.is_some() {
        Signal::Rejected(update)
    } else if update.windows.is_empty() {
        Signal::Pass
    } else {
        Signal::Usage(update)
    }
}

fn app_server_error(error: &Value) -> Signal {
    let message = error["message"].as_str().unwrap_or_default();
    if error["codexErrorInfo"] == "usageLimitExceeded" && !is_per_model_limit(message) {
        Signal::LimitReached { resets_at: None }
    } else {
        Signal::Pass
    }
}

/// `codex exec --json` gives no error code, so the CLI's own limit message is the only signal.
fn exec_error(message: Option<&str>) -> Signal {
    if message.is_some_and(|m| after_limit_prefix(m).is_some() && !is_per_model_limit(m)) {
        Signal::LimitReached { resets_at: None }
    } else {
        Signal::Pass
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UPDATED: &str = include_str!("../tests/fixtures/codex_rate_limits_updated.json");
    const REACHED: &str = include_str!("../tests/fixtures/codex_rate_limits_reached.json");
    const OTHER_BUCKET: &str =
        include_str!("../tests/fixtures/codex_rate_limits_other_bucket.json");
    const READ_RESPONSE: &str = include_str!("../tests/fixtures/codex_rate_limits_response.json");
    const ERROR_LIMIT: &str = include_str!("../tests/fixtures/codex_error_usage_limit.json");
    const ERROR_PER_MODEL: &str =
        include_str!("../tests/fixtures/codex_error_per_model_limit.json");
    const ERROR_OTHER: &str = include_str!("../tests/fixtures/codex_error_other.json");
    const EXEC_ERROR: &str = include_str!("../tests/fixtures/codex_exec_error.json");
    const EXEC_FAILED: &str = include_str!("../tests/fixtures/codex_exec_turn_failed.json");
    const EXEC_PROSE: &str = include_str!("../tests/fixtures/codex_exec_prose.json");

    fn args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    fn window(used: f64, resets_at: i64) -> Window {
        Window { used, resets_at }
    }

    fn expected_windows(primary: f64, secondary: f64) -> UsageUpdate {
        UsageUpdate {
            windows: [
                ("primary".to_owned(), window(primary, 4_102_444_800)),
                ("secondary".to_owned(), window(secondary, 4_103_049_600)),
            ]
            .into(),
            blocked_until: None,
        }
    }

    #[test]
    fn rate_limit_notification_is_a_usage_update_with_both_windows() {
        assert_eq!(
            classify(UPDATED.as_bytes()),
            Signal::Usage(expected_windows(0.42, 0.61))
        );
    }

    #[test]
    fn read_response_carries_the_same_snapshot() {
        assert_eq!(
            classify(READ_RESPONSE.as_bytes()),
            Signal::Usage(expected_windows(0.42, 0.61))
        );
    }

    #[test]
    fn a_reached_snapshot_is_rejected_and_keeps_its_windows() {
        assert_eq!(
            classify(REACHED.as_bytes()),
            Signal::Rejected(expected_windows(1.0, 0.61))
        );
    }

    #[test]
    fn snapshots_of_other_metered_buckets_are_ignored() {
        assert_eq!(classify(OTHER_BUCKET.as_bytes()), Signal::Pass);
    }

    #[test]
    fn a_window_without_a_reset_time_is_skipped_and_percent_is_clamped() {
        let line = br#"{"method":"account/rateLimits/updated","params":{"rateLimits":{"limitId":"codex","primary":{"usedPercent":130,"windowDurationMins":300,"resetsAt":9},"secondary":{"usedPercent":5,"windowDurationMins":10080,"resetsAt":null}}}}"#;
        assert_eq!(
            classify(line),
            Signal::Usage(UsageUpdate {
                windows: [("primary".to_owned(), window(1.0, 9))].into(),
                blocked_until: None
            })
        );
    }

    #[test]
    fn app_server_limit_error_blocks_without_a_reset_time() {
        assert_eq!(
            classify(ERROR_LIMIT.as_bytes()),
            Signal::LimitReached { resets_at: None }
        );
    }

    #[test]
    fn a_retried_error_and_other_error_codes_are_not_a_limit() {
        let retried = ERROR_LIMIT.replace(r#""willRetry":false"#, r#""willRetry":true"#);
        assert_eq!(classify(retried.as_bytes()), Signal::Pass);
        assert_eq!(classify(ERROR_OTHER.as_bytes()), Signal::Pass);
    }

    #[test]
    fn a_per_model_limit_leaves_the_account_usable() {
        assert_eq!(classify(ERROR_PER_MODEL.as_bytes()), Signal::Pass);
    }

    #[test]
    fn exec_json_limit_is_read_from_the_error_and_turn_failed_messages() {
        let limit = Signal::LimitReached { resets_at: None };
        assert_eq!(classify(EXEC_ERROR.as_bytes()), limit);
        assert_eq!(classify(EXEC_FAILED.as_bytes()), limit);
    }

    #[test]
    fn prose_that_mentions_the_limit_is_not_a_limit() {
        assert_eq!(classify(EXEC_PROSE.as_bytes()), Signal::Pass);
    }

    #[test]
    fn unrelated_and_malformed_lines_pass() {
        assert_eq!(
            classify(br#"{"type":"turn.completed","usage":{"input_tokens":1}}"#),
            Signal::Pass
        );
        assert_eq!(classify(b"rateLimits but not json"), Signal::Pass);
        assert_eq!(
            classify(br#"{"id":1,"result":"usage limit"}"#),
            Signal::Pass
        );
        assert_eq!(classify(b""), Signal::Pass);
    }

    #[test]
    fn only_the_two_json_lines_modes_are_supervised() {
        assert!(supervise(&args(&["app-server"])));
        assert!(supervise(&args(&["app-server", "--listen", "stdio://"])));
        assert!(supervise(&args(&["-c", "model=x", "app-server"])));
        assert!(supervise(&args(&["exec", "--json", "hello"])));
        assert!(supervise(&args(&["e", "-m", "gpt", "--json", "hello"])));
        assert!(supervise(&args(&["exec", "resume", "--last", "--json"])));
        assert!(!supervise(&args(&["exec", "hello"])));
        assert!(!supervise(&args(&["hello"])));
        assert!(!supervise(&args(&["app-server-notes"])));
        assert!(!supervise(&args(&["-c", "app-server", "hello"])));
        assert!(!supervise(&args(&["--", "app-server"])));
        assert!(!supervise(&args(&["login", "status"])));
        assert!(!supervise(&args(&[])));
    }
}
