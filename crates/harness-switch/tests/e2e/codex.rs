use std::ffi::OsString;
use std::fs;
use std::io::Read;

use harness_switch::sessions::Sessions;

use crate::sandbox::{Host, Sandbox};

const FAR_RESET: i64 = 4_102_444_800;
const FAR_WEEK: i64 = 4_103_049_600;
const UPDATED: &str = include_str!("../fixtures/codex_rate_limits_updated.json");
const REACHED: &str = include_str!("../fixtures/codex_rate_limits_reached.json");
const INITIALIZE: &str =
    r#"{"id":1,"method":"initialize","params":{"clientInfo":{"name":"t","version":"0"}}}"#;
/// The session the stub names in `exec --json`.
const THREAD: &str = "01a2a402-0000-7000-8000-000000000001";
const TURN_START: &str = r#"{"id":2,"method":"turn/start","params":{"threadId":"t","input":[]}}"#;

fn sandbox(name: &str) -> Sandbox {
    let sandbox = Sandbox::for_cli(name, "codex");
    sandbox.write_config(&["acctA", "acctB"]);
    sandbox
}

fn written_by(sandbox: &Sandbox, account: &str) -> Vec<u8> {
    fs::read(sandbox.fake_dir.join(format!("{account}.out"))).unwrap_or_default()
}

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

/// The wrapper looks for a prompt in these bytes and must change none of them, also not in a last line that no newline ends.
#[test]
fn app_server_gets_the_hosts_bytes_unchanged_before_and_after_the_first_prompt() {
    let sandbox = sandbox("app-server-stdin");
    let long = format!(
        r#"{{"id":3,"method":"x","params":"{}"}}"#,
        "é".repeat(200_000)
    );
    let lines = [
        "not json",
        " {\"id\" : 1}\r",
        INITIALIZE,
        &long,
        TURN_START,
        "",
        &long,
        "{\"id\":4",
    ];
    let mut child = sandbox
        .wrapper(&[])
        .args(["codex", "app-server"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("run wrapper");
    let mut stdin = child.stdin.take().expect("stdin");
    let sent = lines.join("\n");
    std::io::Write::write_all(&mut stdin, sent.as_bytes()).expect("send");
    drop(stdin);
    assert!(child.wait().expect("wait").success());
    let got = fs::read(sandbox.fake_dir.join("acctA.raw")).expect("what the CLI read");
    assert!(
        got == sent.as_bytes(),
        "{} of {} bytes",
        got.len(),
        sent.len()
    );
}

#[test]
fn app_server_limit_blocks_the_account_without_switching_and_the_next_launch_uses_another() {
    let sandbox = sandbox("app-server-limited");
    sandbox.set_behavior("acctA", "limited");
    let lines = run_app_server(&sandbox, &[]);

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
    assert!(output.stdout.ends_with(b"tail"));
    assert!(output.stdout.windows(5).any(|window| window == b"\xff not"));
    assert_eq!(sandbox.usage_of("acctA").blocked_until, None);
}

/// A `codex exec --json` run whose CLI is at work.
#[cfg(unix)]
fn exec_at_work(sandbox: &Sandbox) -> Host {
    sandbox.set_behavior("acctA", "working");
    let mut command = sandbox.wrapper(&[]);
    command.args(["codex", "exec", "--json", "hi"]);
    let mut host = Host::start(command);
    host.read_until("the CLI at work", |line| line == "working");
    host
}

#[cfg(unix)]
#[test]
fn killing_an_exec_json_run_kills_its_cli() {
    let sandbox = sandbox("exec-killed");
    exec_at_work(&sandbox).kill_wrapper();
    assert!(sandbox.stops_working("acctA"), "the CLI works on alone");
}

/// Its stdin comes through the wrapper, so it ends too. Codex 0.179.0 then ends by itself, but this CLI does not look.
#[cfg(unix)]
#[test]
fn killing_an_app_server_in_a_turn_kills_its_cli() {
    let sandbox = sandbox("app-server-killed");
    sandbox.set_behavior("acctA", "working");
    let mut command = sandbox.wrapper(&[]);
    command.args(["codex", "app-server"]);
    let mut host = Host::start(command);
    host.send(INITIALIZE);
    host.send(TURN_START);
    host.read_until("the CLI at work", |line| line == "working");
    host.kill_wrapper();
    assert!(sandbox.stops_working("acctA"), "the CLI works on alone");
}

#[cfg(unix)]
#[test]
fn an_exec_json_run_ends_by_the_signal_that_ended_its_cli() {
    use std::os::unix::process::ExitStatusExt;
    let sandbox = sandbox("exec-signal");
    let host = exec_at_work(&sandbox);
    host.terminate_wrapper();
    assert_eq!(host.wait().1.signal(), Some(15));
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

/// The account `codex <args>` ran on.
fn account_of(sandbox: &Sandbox, args: &[&str]) -> String {
    let output = sandbox
        .wrapper(&[])
        .arg("codex")
        .args(args)
        .output()
        .expect("run wrapper");
    let printed = String::from_utf8_lossy(&output.stdout);
    let named = |account: &&str| {
        printed.starts_with(&format!("acct={account}\n"))
            || output.stdout == written_by(sandbox, account)
    };
    let account = ["acctA", "acctB"].into_iter().find(named);
    for account in ["acctA", "acctB"] {
        let _ = fs::remove_file(sandbox.fake_dir.join(format!("{account}.out")));
    }
    account.expect("one account's output").to_owned()
}

#[test]
fn a_resumed_exec_session_stays_on_its_account_until_that_account_is_out() {
    let sandbox = sandbox("exec-resume");
    assert_eq!(account_of(&sandbox, &["exec", "--json", "hi"]), "acctA");
    sandbox.seed("acctA", &[("primary", 0.5, FAR_WEEK)], None);
    sandbox.seed("acctB", &[("primary", 0.1, FAR_RESET)], None);

    assert_eq!(account_of(&sandbox, &["exec", "new work"]), "acctB");
    for resume in [
        &["exec", "resume", THREAD, "--json", "more"][..],
        &["exec", "resume", THREAD, "more"],
        &["resume", THREAD],
    ] {
        assert_eq!(account_of(&sandbox, resume), "acctA", "{resume:?}");
    }
    let log = sandbox.decision_log();
    let stays = format!("stay account=acctA session={THREAD}");
    assert_eq!(log.matches(&stays).count(), 3, "{log}");
    assert!(log.contains("best-new=acctB"), "{log}");

    sandbox.set_behavior("acctA", "limited");
    let resume = ["exec", "resume", THREAD, "--json", "more"];
    assert_eq!(account_of(&sandbox, &resume), "acctA");
    assert_eq!(account_of(&sandbox, &resume), "acctB");
    assert!(
        sandbox
            .decision_log()
            .contains("pick account=acctB reason=account-spent"),
        "{}",
        sandbox.decision_log()
    );
    let binding = Sessions::new(&sandbox.state, "codex").get(THREAD);
    assert_eq!(binding.expect("bound").account.as_str(), "acctB");
}

#[test]
fn an_exec_session_counts_as_active_until_its_run_ends() {
    let sandbox = sandbox("exec-active");
    sandbox.set_behavior("acctA", "busy");
    let mut run = sandbox
        .wrapper(&[])
        .args(["codex", "exec", "--json", "hi"])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("start wrapper");
    let binding = sandbox
        .state
        .join("codex-sessions")
        .join(format!("{THREAD}.json"));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !binding.exists() {
        assert!(std::time::Instant::now() < deadline, "bound at its start");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    fs::remove_file(&binding).expect("a cleanup takes the binding of a long run");
    sandbox.set_behavior("acctA", "ok");
    let mut printed = Vec::new();
    let mut stdout = run.stdout.take().expect("stdout");
    stdout.read_to_end(&mut printed).expect("read the run");
    assert_eq!(run.wait().expect("wait").code(), Some(0));
    assert!(printed.ends_with(b"tail"));
    assert!(binding.exists());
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

/// The caller's `~/.codex` with a config file, global instructions and a skills folder, as a user has it.
fn caller_codex(sandbox: &Sandbox) -> std::path::PathBuf {
    let caller = sandbox.home.join(".codex");
    fs::create_dir_all(caller.join("skills").join("mine")).expect("caller skills");
    fs::write(
        caller.join("config.toml"),
        "[mcp_servers.rea]\ncommand = \"rea\"\n",
    )
    .expect("config");
    fs::write(caller.join("AGENTS.md"), "be brief").expect("instructions");
    caller
}

fn entries(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .expect("account home")
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}

#[test]
fn account_add_runs_codex_login_with_the_callers_config_and_shared_sessions() {
    let sandbox = Sandbox::for_cli("codex-account-add", "codex");
    sandbox.install_fake_as("codex");
    let caller = caller_codex(&sandbox);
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

    fs::write(caller.join("sessions").join("rollout.jsonl"), b"{}")
        .expect("write through shared dir");
    assert!(home.join("sessions").join("rollout.jsonl").exists());
    assert_eq!(
        entries(&home),
        ["AGENTS.md", "config.toml", "sessions", "skills"]
    );
    fs::write(home.join("config.toml"), "model = \"m\"\n").expect("Codex writes its config");
    assert_eq!(
        fs::read_to_string(caller.join("config.toml")).expect("caller config"),
        "model = \"m\"\n"
    );
}

#[test]
fn a_start_on_an_older_account_home_links_the_callers_config_and_keeps_the_accounts_own_files() {
    let sandbox = sandbox("codex-repair");
    let caller = caller_codex(&sandbox);
    fs::write(caller.join("hooks.json"), "{}").expect("caller hooks");
    let home = sandbox.home_of("acctA");
    fs::create_dir_all(home.join("skills").join(".system")).expect("bundled skills");
    fs::write(home.join("hooks.json"), "own").expect("own hooks");
    fs::write(home.join("state_5.sqlite"), "own").expect("own state");

    let output = sandbox
        .wrapper(&[])
        .args(["codex", "exec", "hi"])
        .output()
        .expect("run wrapper");
    assert!(String::from_utf8_lossy(&output.stdout).starts_with("acct=acctA\n"));
    assert_eq!(
        fs::read_to_string(home.join("config.toml")).expect("linked config"),
        fs::read_to_string(caller.join("config.toml")).expect("caller config")
    );
    assert!(home.join("skills").join("mine").is_dir());
    assert_eq!(
        fs::read_to_string(home.join("hooks.json")).expect("own hooks"),
        "own"
    );
    assert_eq!(
        entries(&home),
        [
            "AGENTS.md",
            "config.toml",
            "hooks.json",
            "skills",
            "state_5.sqlite"
        ]
    );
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

/// Codex 0.179.0's answer to `account/rateLimits/read` on a plan with no 5-hour window.
const WEEKLY_ONLY: &str = include_str!("../fixtures/codex_rate_limits_response_weekly_only.json");
const HOUR: i64 = 3_600;
const DAY: i64 = 24 * HOUR;
const FIVE_HOURS: i64 = 300;
const WEEK: i64 = 10_080;
const THIRTY_DAYS: i64 = 43_200;

/// Used percent, length in minutes and seconds until the reset.
type Reading = (i64, i64, i64);

fn put_windows(
    snapshot: &mut serde_json::Value,
    primary: Option<Reading>,
    secondary: Option<Reading>,
) {
    let window = |(used, minutes, resets_in): Reading| {
        serde_json::json!({
            "usedPercent": used,
            "windowDurationMins": minutes,
            "resetsAt": harness_switch::clock::now() + resets_in,
        })
    };
    snapshot["primary"] = primary.map_or(serde_json::Value::Null, window);
    snapshot["secondary"] = secondary.map_or(serde_json::Value::Null, window);
}

fn answer(primary: Reading, secondary: Option<Reading>) -> String {
    let mut line: serde_json::Value = serde_json::from_str(WEEKLY_ONLY).expect("fixture");
    let result = &mut line["result"];
    for snapshot in ["/rateLimits", "/rateLimitsByLimitId/codex"] {
        let snapshot = result.pointer_mut(snapshot).expect("snapshot");
        put_windows(snapshot, Some(primary), secondary);
    }
    line.to_string()
}

/// An `account/rateLimits/updated` notification, which can leave out windows that still apply.
fn update(primary: Option<Reading>, secondary: Option<Reading>) -> String {
    let mut line: serde_json::Value = serde_json::from_str(UPDATED).expect("fixture");
    put_windows(&mut line["params"]["rateLimits"], primary, secondary);
    line.to_string()
}

/// Runs a session that gets `line` from Codex on `account`, with both accounts in the pool, and returns what the host
/// saw of it.
fn session_on(sandbox: &Sandbox, account: &str, line: String) -> serde_json::Value {
    let lines = app_server_prints(sandbox, account, &[line]);
    let seen = lines.iter().find(|line| line.contains("rateLimits"));
    serde_json::from_str(seen.expect("a usage line")).expect("json")
}

fn app_server_prints(sandbox: &Sandbox, account: &str, lines: &[String]) -> Vec<String> {
    sandbox.set_script(account, lines);
    let config = fs::read_to_string(&sandbox.config).expect("config");
    sandbox.write_raw_config(&format!(
        "{config}[codex.accounts.{account}]\npriority = -1\n"
    ));
    let seen = run_app_server(sandbox, &[]);
    sandbox.write_raw_config(&config);
    seen
}

fn next_start(sandbox: &Sandbox) -> String {
    let output = sandbox
        .wrapper(&[])
        .args(["codex", "exec", "hi"])
        .output()
        .expect("run wrapper");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let first = stdout.lines().next().unwrap_or_default();
    first.strip_prefix("acct=").unwrap_or_default().to_owned()
}

#[test]
fn the_length_codex_reports_decides_which_window_is_the_deadline() {
    for (why, a, b, expected) in [
        (
            "the week that resets first is spent first",
            ((10, WEEK, 6 * DAY), None),
            ((50, WEEK, DAY), None),
            "acctB",
        ),
        (
            "a well-used week is still spent before it resets",
            ((90, WEEK, DAY), None),
            ((50, WEEK, 6 * DAY), None),
            "acctA",
        ),
        (
            "a week counts the same in either place",
            ((10, FIVE_HOURS, HOUR), Some((10, WEEK, 6 * DAY))),
            ((50, WEEK, DAY), None),
            "acctB",
        ),
        (
            "a nearly full 5-hour window sends a new session elsewhere",
            ((97, FIVE_HOURS, HOUR), Some((10, WEEK, DAY))),
            ((50, WEEK, 6 * DAY), None),
            "acctB",
        ),
        (
            "a free plan's 30 days are lost at their reset too",
            ((90, THIRTY_DAYS, DAY), None),
            ((10, WEEK, 6 * DAY), None),
            "acctA",
        ),
    ] {
        let sandbox = sandbox("window-length");
        session_on(&sandbox, "acctA", answer(a.0, a.1));
        session_on(&sandbox, "acctB", answer(b.0, b.1));
        assert_eq!(next_start(&sandbox), expected, "{why}");
    }
}

#[test]
fn a_week_that_is_95_percent_used_takes_no_new_session_but_keeps_the_ones_it_has() {
    for (used, new) in [(94, "acctA"), (95, "acctB")] {
        let sandbox = sandbox("nearly-used-up");
        assert_eq!(account_of(&sandbox, &["exec", "--json", "hi"]), "acctA");
        session_on(&sandbox, "acctB", answer((50, WEEK, 6 * DAY), None));
        session_on(&sandbox, "acctA", answer((used, WEEK, DAY), None));
        assert_eq!(account_of(&sandbox, &["exec", "new work"]), new, "{used}%");
        let resume = ["exec", "resume", THREAD, "more"];
        assert_eq!(account_of(&sandbox, &resume), "acctA", "{used}%");
    }
}

#[test]
fn status_shows_a_week_reported_alone_as_the_deadline_and_not_as_a_short_window() {
    let sandbox = sandbox("weekly-status");
    session_on(&sandbox, "acctA", answer((10, WEEK, 6 * DAY), None));
    let output = sandbox
        .wrapper(&[])
        .args(["status", "codex", "--json"])
        .output()
        .expect("run status");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).expect("status JSON");
    let account = &json["clis"][0]["accounts"][0];
    assert_eq!(account["windows"][0]["name"], "primary");
    assert_eq!(account["deadline"], account["windows"][0]["resets_at"]);
    assert_eq!(account["priming"]["short_window"], "unknown");
}

fn write_record_without_lengths(sandbox: &Sandbox, account: &str, used: f64, resets_in: i64) {
    let now = harness_switch::clock::now();
    let file = sandbox
        .store()
        .file(&harness_switch::usage::AccountId::new(account));
    fs::create_dir_all(file.parent().expect("state folder")).expect("state folder");
    let resets_at = now + resets_in;
    fs::write(
        file,
        format!(
            r#"{{"windows":{{"primary":{{"used":{used},"resets_at":{resets_at}}}}},"blocked_until":null,"updated_at":{now}}}"#
        ),
    )
    .expect("record");
}

#[test]
fn a_record_from_before_lengths_were_kept_counts_as_a_week_when_five_hours_cannot_hold_it() {
    let sandbox = sandbox("old-record");
    write_record_without_lengths(&sandbox, "acctA", 0.1, 6 * DAY);
    write_record_without_lengths(&sandbox, "acctB", 0.5, DAY);
    assert_eq!(next_start(&sandbox), "acctB");
    session_on(&sandbox, "acctA", answer((10, WEEK, 6 * DAY), None));
    assert_eq!(
        next_start(&sandbox),
        "acctB",
        "a new reading of one account does not push the other one back"
    );
}

#[test]
fn the_next_reading_corrects_a_record_from_before_lengths_were_kept() {
    let sandbox = sandbox("old-record-corrected");
    write_record_without_lengths(&sandbox, "acctA", 0.9, 2 * HOUR);
    write_record_without_lengths(&sandbox, "acctB", 0.5, 6 * DAY);
    assert_eq!(
        next_start(&sandbox),
        "acctB",
        "two hours fit in a 5-hour window"
    );
    session_on(&sandbox, "acctA", answer((90, WEEK, 2 * HOUR), None));
    assert_eq!(next_start(&sandbox), "acctA");
}

#[test]
fn a_week_that_codex_reports_in_another_place_replaces_the_earlier_reading() {
    let sandbox = sandbox("window-moved");
    let both = answer((10, FIVE_HOURS, HOUR), Some((60, WEEK, DAY)));
    session_on(&sandbox, "acctA", both);
    session_on(&sandbox, "acctA", answer((10, WEEK, 6 * DAY), None));
    session_on(&sandbox, "acctB", answer((50, WEEK, 3 * DAY), None));
    assert_eq!(next_start(&sandbox), "acctB");
}

#[test]
fn the_pool_averages_windows_of_one_length_wherever_codex_puts_them() {
    let sandbox = sandbox("pool-by-length");
    let both = || answer((80, FIVE_HOURS, HOUR), Some((20, WEEK, 3 * DAY)));
    session_on(&sandbox, "acctB", both());
    let seen = session_on(&sandbox, "acctA", answer((40, WEEK, 6 * DAY), None));
    let week = &sandbox.usage_of("acctB").windows["secondary"];
    for snapshot in ["/rateLimits", "/rateLimitsByLimitId/codex"] {
        let snapshot = seen["result"].pointer(snapshot).expect("snapshot");
        assert_eq!(
            snapshot["primary"],
            serde_json::json!({
                "usedPercent": 30,
                "windowDurationMins": WEEK,
                "resetsAt": week.resets_at,
            })
        );
        assert_eq!(snapshot["secondary"], serde_json::Value::Null);
    }

    let seen = session_on(&sandbox, "acctB", both());
    let snapshot = &seen["result"]["rateLimits"];
    assert_eq!(snapshot["primary"]["usedPercent"], 80);
    assert_eq!(snapshot["primary"]["windowDurationMins"], FIVE_HOURS);
    assert_eq!(snapshot["secondary"]["usedPercent"], 30);
}

const LIMIT_ERROR: &str = include_str!("../fixtures/codex_error_usage_limit.json");
const SPENT_WEEK: Reading = (100, WEEK, 4 * DAY);
const FREE_PLAN: Reading = (10, THIRTY_DAYS, 3 * DAY);

fn next_start_after(sandbox: &Sandbox, lines: &[String]) -> String {
    let resets_last = (50, WEEK, 5 * DAY);
    session_on(sandbox, "acctB", answer(resets_last, None));
    app_server_prints(sandbox, "acctA", lines);
    next_start(sandbox)
}

#[test]
fn a_full_reading_ends_what_the_old_plan_left_behind() {
    let both = answer((10, FIVE_HOURS, HOUR), Some(SPENT_WEEK));
    let limit = LIMIT_ERROR.trim_end().to_owned();
    for (why, lines) in [
        ("a spent week", vec![both, answer(FREE_PLAN, None)]),
        (
            "a week whose limit was hit",
            vec![
                update(Some(SPENT_WEEK), None),
                limit.clone(),
                answer(FREE_PLAN, None),
            ],
        ),
        (
            "the same, when an update names the new window first",
            vec![
                update(Some(SPENT_WEEK), None),
                limit,
                update(Some(FREE_PLAN), None),
                answer(FREE_PLAN, None),
            ],
        ),
    ] {
        let sandbox = sandbox("plan-change");
        assert_eq!(next_start_after(&sandbox, &lines), "acctA", "{why}");
        let usage = sandbox.usage_of("acctA");
        assert_eq!(usage.windows.len(), 1, "{why}: {usage:?}");
        assert_eq!(usage.blocked_until, None, "{why}");
    }
}

#[test]
fn a_resumed_session_leaves_its_spent_account_until_a_full_reading_ends_the_old_week() {
    let sandbox = sandbox("plan-change-resumed");
    let config = fs::read_to_string(&sandbox.config).expect("config");
    sandbox.write_raw_config(&format!("{config}storm_starts_per_minute = 0\n"));
    let resume = |session: &str| account_of(&sandbox, &["exec", "resume", session, "more"]);
    let sessions = [1, 2, 3].map(|n| format!("01a2a402-0000-7000-8000-00000000000{n}"));
    for session in &sessions {
        assert_eq!(resume(session), "acctA");
    }
    let mut command = sandbox.wrapper(&[]);
    command.args(["codex", "app-server"]);
    let mut on_a = Host::start(command);
    let mut reports = |lines: &[String]| {
        sandbox.set_script("acctA", lines);
        on_a.send(TURN_START);
        on_a.read_until("turn/completed", |line| line.contains("turn/completed"));
    };
    let [at_limit, after_update, after_reading] = &sessions;

    let limit = LIMIT_ERROR.trim_end().to_owned();
    reports(&[update(Some(SPENT_WEEK), None), limit]);
    assert_eq!(resume(at_limit), "acctB");
    reports(&[update(Some(FREE_PLAN), None)]);
    assert_eq!(resume(after_update), "acctB");
    reports(&[answer(FREE_PLAN, None)]);
    assert_eq!(resume(after_reading), "acctA");
    assert_eq!(account_of(&sandbox, &["exec", "new work"]), "acctA");
    assert_eq!(resume(at_limit), "acctB", "it stays where it went");
}

#[test]
fn a_limit_on_the_new_plan_lasts_until_the_new_window_resets() {
    let sandbox = sandbox("plan-change-limited");
    let reached = answer((100, THIRTY_DAYS, 3 * DAY), None).replace(
        r#""rateLimitReachedType":null"#,
        r#""rateLimitReachedType":"rate_limit_reached""#,
    );
    let both = answer((10, FIVE_HOURS, HOUR), Some(SPENT_WEEK));
    assert_eq!(next_start_after(&sandbox, &[both, reached]), "acctB");
    let usage = sandbox.usage_of("acctA");
    assert_eq!(
        usage.blocked_until,
        Some(usage.windows["primary"].resets_at)
    );
}

#[test]
fn a_spent_week_holds_until_a_full_reading_says_it_is_gone() {
    let both = answer((10, FIVE_HOURS, HOUR), Some(SPENT_WEEK));
    let limit = LIMIT_ERROR.trim_end().to_owned();
    let spent = update(Some(SPENT_WEEK), None);
    let mut empty: serde_json::Value = serde_json::from_str(WEEKLY_ONLY).expect("fixture");
    put_windows(&mut empty["result"]["rateLimits"], None, None);
    let empty = empty.to_string();
    let unconfirmed = answer(FREE_PLAN, None).replace(
        r#""ordinaryUsageAllowed":true"#,
        r#""ordinaryUsageAllowed":null"#,
    );
    for (why, lines) in [
        (
            "updates leave windows out",
            vec![
                both.clone(),
                update(None, None),
                update(Some((11, FIVE_HOURS, HOUR)), None),
            ],
        ),
        ("an answer can name no window", vec![both, empty]),
        (
            "Codex does not say that the account can be used",
            vec![spent.clone(), limit.clone(), unconfirmed],
        ),
        (
            "an answer from before the limit can come in after it, with a reset that is some seconds off",
            vec![spent, limit.clone(), answer((90, WEEK, 4 * DAY + 13), None)],
        ),
        (
            "the same, when no window says how long the limit lasts",
            vec![limit, answer((90, WEEK, 4 * DAY), None)],
        ),
    ] {
        let sandbox = sandbox("still-spent");
        assert_eq!(next_start_after(&sandbox, &lines), "acctB", "{why}");
        let usage = sandbox.usage_of("acctA");
        let full = usage.windows.values().any(|window| window.used >= 1.0);
        assert!(full || usage.blocked_until.is_some(), "{why}: {usage:?}");
    }
}
