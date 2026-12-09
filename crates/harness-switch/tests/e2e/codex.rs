//! Codex picks its account at launch and is only observed afterwards: no mid-session switch.

use std::ffi::OsString;
use std::fs;

use crate::sandbox::{Host, Sandbox};

const FAR_RESET: i64 = 4_102_444_800;
const FAR_WEEK: i64 = 4_103_049_600;
const UPDATED: &str = include_str!("../fixtures/codex_rate_limits_updated.json");
const REACHED: &str = include_str!("../fixtures/codex_rate_limits_reached.json");
const INITIALIZE: &str =
    r#"{"id":1,"method":"initialize","params":{"clientInfo":{"name":"t","version":"0"}}}"#;
const TURN_START: &str = r#"{"id":2,"method":"turn/start","params":{"threadId":"t","input":[]}}"#;

fn sandbox(name: &str) -> Sandbox {
    let sandbox = Sandbox::for_cli(name, "codex");
    sandbox.write_config(&["acctA", "acctB"]);
    sandbox
}

/// Everything the fake CLI wrote to its stdout.
fn written_by(sandbox: &Sandbox, account: &str) -> Vec<u8> {
    fs::read(sandbox.fake_dir.join(format!("{account}.out"))).unwrap_or_default()
}

/// One turn through `codex app-server`, optionally behind a tracer such as strace.
pub fn run_app_server(sandbox: &Sandbox, prefix: &[OsString]) -> Vec<String> {
    let mut command = sandbox.wrapper(prefix);
    command.args(["codex", "app-server"]);
    let mut host = Host::start(command);
    host.send(INITIALIZE);
    host.send(TURN_START);
    host.read_until("turn/completed", |line| line.contains("turn/completed"));
    let (lines, status) = host.finish();
    assert_eq!(status.code(), Some(0));
    lines
}

fn windows_of(sandbox: &Sandbox, account: &str) -> (f64, f64) {
    let usage = sandbox.usage_of(account);
    (
        usage.windows["primary"].used,
        usage.windows["secondary"].used,
    )
}

#[test]
fn app_server_lines_reach_the_host_unchanged_and_usage_is_recorded() {
    let sandbox = sandbox("app-server-ok");
    let lines = run_app_server(&sandbox, &[]);

    let expected = String::from_utf8(written_by(&sandbox, "acctA")).expect("utf-8");
    assert_eq!(format!("{}\n", lines.join("\n")), expected);
    assert!(expected.contains("ok from acctA"));
    let received = sandbox.fake_note("acctA.stdin");
    assert_eq!(
        received.lines().collect::<Vec<_>>(),
        [INITIALIZE, TURN_START]
    );

    assert_eq!(windows_of(&sandbox, "acctA"), (0.42, 0.61));
    let usage = sandbox.usage_of("acctA");
    assert_eq!(usage.windows["primary"].resets_at, FAR_RESET);
    assert_eq!(usage.blocked_until, None);
    assert!(sandbox.fake_note("acctB.args").is_empty());
}

#[test]
fn app_server_limit_blocks_the_account_without_switching_and_the_next_launch_uses_another() {
    let sandbox = sandbox("app-server-limited");
    sandbox.set_behavior("acctA", "limited");
    let lines = run_app_server(&sandbox, &[]);

    // The limit error reaches the host as the CLI wrote it, and no second CLI is started.
    let expected = String::from_utf8(written_by(&sandbox, "acctA")).expect("utf-8");
    assert_eq!(format!("{}\n", lines.join("\n")), expected);
    assert!(expected.contains("usageLimitExceeded"));
    assert!(sandbox.fake_note("acctB.args").is_empty());

    let usage = sandbox.usage_of("acctA");
    assert_eq!(usage.blocked_until, Some(FAR_RESET));
    let log = sandbox.decision_log();
    assert!(
        log.contains(&format!("limit account=acctA blocked-until={FAR_RESET}")),
        "{log}"
    );

    let next = sandbox
        .wrapper(&[])
        .args(["codex", "exec", "hi"])
        .output()
        .expect("run wrapper");
    assert!(String::from_utf8_lossy(&next.stdout).starts_with("acct=acctB\n"));
}

#[test]
fn exec_json_output_is_copied_byte_for_byte_and_the_exit_code_is_the_clis() {
    let sandbox = sandbox("exec-ok");
    let output = sandbox
        .wrapper(&[])
        .args(["codex", "exec", "--json", "hi"])
        .output()
        .expect("run wrapper");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(output.stdout, written_by(&sandbox, "acctA"));
    // The fake ends on an unterminated line and writes one that is not UTF-8; both must survive.
    assert!(output.stdout.ends_with(b"tail"));
    assert!(output.stdout.windows(5).any(|window| window == b"\xff not"));
    assert_eq!(sandbox.usage_of("acctA").blocked_until, None);
}

#[test]
fn exec_json_limit_has_no_reset_time_so_the_account_waits_a_short_while() {
    let sandbox = sandbox("exec-limited");
    sandbox.set_behavior("acctA", "limited");
    let before = harness_switch::clock::now();
    let output = sandbox
        .wrapper(&[])
        .args(["codex", "exec", "--json", "hi"])
        .output()
        .expect("run wrapper");
    let after = harness_switch::clock::now();

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stdout, written_by(&sandbox, "acctA"));
    let until = sandbox
        .usage_of("acctA")
        .blocked_until
        .expect("the limit blocks the account");
    assert!((before + 3600..=after + 3600).contains(&until), "{until}");
    assert_eq!(sandbox.usage_of("acctB").blocked_until, None);
}

#[test]
fn modes_that_are_not_json_lines_keep_their_stdio_and_record_nothing() {
    let sandbox = sandbox("codex-plain");
    sandbox.set_behavior("acctA", "limited");
    let output = sandbox
        .wrapper(&[])
        .env("FAKE_EXIT", "7")
        .stderr(std::process::Stdio::piped())
        .args(["codex", "exec", "hello"])
        .output()
        .expect("run wrapper");
    assert_eq!(output.stdout, b"acct=acctA\nraw\x00\xff\n");
    assert!(String::from_utf8_lossy(&output.stderr).contains("to-stderr"));
    assert_eq!(output.status.code(), Some(7));
    assert!(written_by(&sandbox, "acctA").is_empty());
    assert!(
        !sandbox
            .store()
            .file(&harness_switch::usage::AccountId::new("acctA"))
            .exists()
    );
}

#[test]
fn account_add_runs_codex_login_and_shares_only_the_sessions_directory() {
    let sandbox = Sandbox::for_cli("codex-account-add", "codex");
    sandbox.install_fake_as("codex");
    let output = sandbox
        .wrapper(&[])
        .args(["account", "add", "codex", "work"])
        .output()
        .expect("run wrapper");
    assert_eq!(output.status.code(), Some(0));

    let home = sandbox.data.join("accounts").join("codex").join("work");
    let login = sandbox.fake_note("login.txt");
    assert!(
        login.contains(&format!("home={}", home.display())),
        "{login}"
    );
    assert!(login.contains("args=login"), "{login}");

    let shared = sandbox.home.join(".codex").join("sessions");
    fs::write(shared.join("rollout.jsonl"), b"{}").expect("write through shared dir");
    assert!(home.join("sessions").join("rollout.jsonl").exists());
    let mut entries: Vec<_> = fs::read_dir(&home)
        .expect("account home")
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .collect();
    entries.sort();
    assert_eq!(entries, ["sessions"]);
}

#[test]
fn the_default_account_is_the_codex_home_the_cli_itself_would_use() {
    let sandbox = Sandbox::for_cli("codex-default-home", "codex");
    sandbox.install_fake_as("codex");
    let run = |custom: Option<&std::path::Path>| {
        let mut command = sandbox.wrapper(&[]);
        if let Some(dir) = custom {
            command.env("CODEX_HOME", dir);
        }
        let output = command.args(["codex", "exec", "hi"]).output().expect("run");
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    assert!(run(None).starts_with("acct=.codex\n"));
    assert!(run(Some(&sandbox.root.join("elsewhere"))).starts_with("acct=elsewhere\n"));
}

#[test]
fn app_server_shows_the_pool_and_when_every_account_is_out_the_soonest_reset() {
    let sandbox = sandbox("app-server-pooled");
    // acctB ran out earlier and comes back at 2099-12-31T19:00Z, 5 hours before acctA.
    let sooner = FAR_RESET - 5 * 3600;
    sandbox.seed(
        "acctB",
        &[("primary", 1.0, sooner), ("secondary", 0.21, FAR_WEEK)],
        Some(sooner),
    );
    let limit = r#"{"method":"error","params":{"error":{"message":"You’ve hit your usage limit. Try again at Jan 1st, 2100 12:00 AM.","codexErrorInfo":"usageLimitExceeded","additionalDetails":null,"misalignment":null},"willRetry":false,"threadId":"t","turnId":"u"}}"#;
    sandbox.set_script(
        "acctA",
        &[UPDATED.trim_end(), REACHED.trim_end(), limit].map(str::to_owned),
    );
    let lines = run_app_server(&sandbox, &[]);

    // Before, the host got exactly what acctA's CLI wrote. Now the same bytes carry the mean over both accounts
    // and, once both are out, acctB's sooner reset.
    let printed = String::from_utf8(written_by(&sandbox, "acctA")).expect("utf-8");
    let expected = printed
        .replace(r#""usedPercent":42"#, r#""usedPercent":71"#)
        .replace(r#""usedPercent":61"#, r#""usedPercent":41"#)
        .replace(&FAR_RESET.to_string(), &sooner.to_string())
        .replace("Jan 1st, 2100 12:00 AM", "Dec 31st, 2099 7:00 PM");
    assert_ne!(expected, printed);
    assert_eq!(format!("{}\n", lines.join("\n")), expected);
    assert_eq!(sandbox.usage_of("acctA").blocked_until, Some(FAR_RESET));
}
