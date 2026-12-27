//! An account whose sign-in is gone. The stub prints what the real CLIs print then.

use std::fs;
use std::io::Write;
use std::process::Stdio;

use harness_switch::sessions::Sessions;
use harness_switch::usage::AccountId;
use serde_json::Value;

use crate::sandbox::{Running, SESSION, Sandbox, fake_exe, user_message};

const PRINT: &[&str] = &["claude", "-p", "hi", "--output-format", "stream-json"];

/// One way to start a session on each CLI, or two. An added Antigravity account runs on Linux only.
const STARTS: &[(&str, &[&str])] = &[
    ("claude", &[]),
    ("claude", PRINT),
    ("codex", &["codex", "exec", "--json", "hi"]),
    ("codex", &["codex", "app-server"]),
    #[cfg(target_os = "linux")]
    (
        "antigravity",
        &["antigravity", "-p", "hi", "--output-format", "json"],
    ),
    #[cfg(target_os = "linux")]
    ("antigravity", &["antigravity", "acp"]),
];

fn sandbox(cli: &'static str) -> Sandbox {
    let sandbox = Sandbox::for_cli("signed-out", cli);
    sandbox.write_raw_config(&format!(
        "[{cli}]\nbinary = '{}'\ndefault_account = false\nstrategy = 'fill-first'\n",
        fake_exe().display()
    ));
    for account in ["acctA", "acctB"] {
        run(&sandbox, &["account", "add", cli, account], "");
        aged(&sandbox, account, 120);
    }
    sandbox
}

/// Everything the wrapper says, on stdout and stderr.
fn run(sandbox: &Sandbox, args: &[&str], input: &str) -> String {
    let mut wrapper = Running(
        sandbox
            .wrapper(&[])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run wrapper"),
    );
    let mut stdin = wrapper.stdin.take().expect("stdin");
    // A CLI that has ended already takes no more input.
    let _ = stdin.write_all(input.as_bytes());
    drop(stdin);
    let output = wrapper.output();
    String::from_utf8_lossy(&[output.stdout, output.stderr].concat()).into_owned()
}

/// Starts a session that last ran on `acctA`, where the CLI has such a thing.
fn start(sandbox: &Sandbox, args: &[&str]) -> String {
    let stream = sandbox.stream_args();
    let stream: Vec<_> = stream.iter().map(String::as_str).collect();
    let (args, input) = match args {
        [] => {
            Sessions::new(&sandbox.state, "claude")
                .bind(
                    SESSION,
                    &AccountId::new("acctA"),
                    harness_switch::clock::now(),
                )
                .expect("bind");
            (&stream[..], user_message("hi"))
        }
        [_, "app-server"] => (args, r#"{"id":2,"method":"turn/start","params":{}}"#.into()),
        [_, "acp"] => (args, [
            r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{}}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":"5f4f5ae2-9519-40ca-add4-f76886ed463d"}}"#,
        ].join("\n")),
        _ => (args, String::new()),
    };
    run(sandbox, args, &format!("{input}\n"))
}

/// Dates the account's latest reading or check `seconds` back.
fn aged(sandbox: &Sandbox, account: &str, seconds: i64) {
    dated(sandbox, account, "updated_at", seconds);
}

/// Dates `field` of the account's record `seconds` back, if it has a record.
fn dated(sandbox: &Sandbox, account: &str, field: &str, seconds: i64) {
    let file = sandbox.store().file(&AccountId::new(account));
    let Ok(record) = fs::read(&file) else {
        return;
    };
    let mut record: Value = serde_json::from_slice(&record).expect("json");
    record[field] = (harness_switch::clock::now() - seconds).into();
    fs::write(&file, record.to_string()).expect("write record");
}

fn checks(sandbox: &Sandbox, account: &str) -> usize {
    sandbox
        .fake_note(&format!("{account}.checks"))
        .lines()
        .count()
}

fn status_of(sandbox: &Sandbox, account: &str) -> Value {
    let file = sandbox.root.join("status.json");
    let status = sandbox
        .wrapper(&[])
        .args(["status", sandbox.cli, "--json"])
        .stdout(fs::File::create(&file).expect("file"))
        .status()
        .expect("status");
    assert!(status.success());
    let report: Value = serde_json::from_slice(&fs::read(&file).expect("read")).expect("json");
    let accounts = report["clis"][0]["accounts"].as_array().expect("accounts");
    let found = accounts.iter().find(|entry| entry["account"] == account);
    found.expect("the account").clone()
}

#[test]
fn a_signed_out_claude_account_is_left_out_and_status_says_so() {
    is_left_out("claude");
}

#[test]
fn a_signed_out_codex_account_is_left_out_and_status_says_so() {
    is_left_out("codex");
}

#[test]
fn a_resumed_codex_session_leaves_the_account_that_is_signed_out() {
    let sandbox = sandbox("codex");
    let thread = "01a2a402-0000-7000-8000-000000000001";
    let resume = ["codex", "exec", "resume", thread, "--json", "more"];
    assert!(start(&sandbox, &resume).contains("ok from acctA"));
    sandbox.set_behavior("acctA", "revoked");
    start(&sandbox, &resume);
    let output = start(&sandbox, &resume);
    assert!(output.contains("ok from acctB"), "{output}");
}

/// A session saved on another provider goes on there without the account's sign-in. When that provider turns it down for want
/// of a key, Codex says the same as for an account without a sign-in.
#[test]
fn a_codex_session_on_another_provider_takes_no_account_out() {
    let thread = "01a2a402-0000-7000-8000-000000000001";
    for args in [
        &["codex", "exec", "resume", thread, "--json", "more"][..],
        &["codex", "app-server"],
    ] {
        let sandbox = sandbox("codex");
        let codex = sandbox.home.join(".codex");
        fs::create_dir_all(&codex).expect("the caller's folder");
        fs::write(
            codex.join("config.toml"),
            "model_provider = \"px\"\n[model_providers.px]\nname = \"P\"\nbase_url = \"http://127.0.0.1:9/v1\"\nrequires_openai_auth = true\n",
        )
        .expect("config");
        sandbox.set_behavior("acctA", "keyless");
        for _ in 0..3 {
            let output = start(&sandbox, args);
            assert!(output.contains("Missing bearer"), "{args:?}: {output}");
        }
        let account = status_of(&sandbox, "acctA");
        assert_eq!(account["signed_out_since"], Value::Null, "{args:?}");
        assert_eq!(account["rank"], 1, "{args:?}");
        assert_eq!(checks(&sandbox, "acctA"), 1, "{args:?}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_signed_out_antigravity_account_is_left_out_and_status_says_so() {
    is_left_out("antigravity");
}

/// Once a start finds `acctA` signed out, the next one uses another account.
fn is_left_out(cli: &'static str) {
    for &(_, args) in STARTS.iter().filter(|(of, _)| *of == cli) {
        for behavior in ["signed-out", "revoked"] {
            let case = format!("{cli} {args:?} {behavior}");
            let sandbox = sandbox(cli);
            assert_eq!(
                status_of(&sandbox, "acctA")["signed_out_since"],
                Value::Null
            );
            sandbox.set_behavior("acctA", behavior);
            let first = start(&sandbox, args);
            // Only a Claude Code session that gets its turns on stdin can move when one failed.
            assert_eq!(
                first.contains("ok from acctB"),
                args.is_empty(),
                "{case}: {first}"
            );
            let second = start(&sandbox, args);
            assert!(second.contains("ok from acctB"), "{case}: {second}");

            let account = status_of(&sandbox, "acctA");
            assert!(account["signed_out_since"].is_string(), "{case}");
            assert_eq!(account["rank"], Value::Null, "{case}");
            assert_eq!(status_of(&sandbox, "acctB")["rank"], 1, "{case}");
            let table = run(&sandbox, &["status", cli], "");
            assert!(table.contains("signed out"), "{case}: {table}");
            let hint = format!("harness-switch account add {cli} acctA");
            assert!(table.contains(&hint), "{case}: {table}");
            assert!(run(&sandbox, &["account", "list", cli], "").contains("\tsigned-out\n"));
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn an_old_reading_of_a_signed_out_antigravity_account_sends_no_session_there() {
    for behavior in ["signed-out", "revoked"] {
        let sandbox = sandbox("antigravity");
        sandbox.set_behavior("acctA", behavior);
        aged(&sandbox, "acctA", 700);
        for (_, args) in STARTS.iter().filter(|(cli, _)| *cli == "antigravity") {
            let output = start(&sandbox, args);
            assert!(output.contains("ok from acctB"), "{behavior}: {output}");
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn an_antigravity_sign_in_lost_right_after_a_reading_costs_one_start() {
    for (_, args) in STARTS.iter().filter(|(cli, _)| *cli == "antigravity") {
        for behavior in ["signed-out", "revoked"] {
            let case = format!("{args:?} {behavior}");
            let sandbox = sandbox("antigravity");
            aged(&sandbox, "acctA", 5);
            sandbox.set_behavior("acctA", behavior);
            let before = checks(&sandbox, "acctA");
            let first = start(&sandbox, args);
            assert!(!first.contains("ok from"), "{case}: {first}");
            for _ in 0..3 {
                let output = start(&sandbox, args);
                assert!(output.contains("ok from acctB"), "{case}: {output}");
            }
            assert_eq!(checks(&sandbox, "acctA"), before + 1, "{case}");
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn an_offline_antigravity_account_is_checked_once_a_minute_and_stays_in() {
    for (_, args) in STARTS.iter().filter(|(cli, _)| *cli == "antigravity") {
        let sandbox = sandbox("antigravity");
        sandbox.write_raw_config(&format!(
            "[antigravity]\nbinary = '{}'\ndefault_account = false\nstrategy = 'fill-first'\nstorm_starts_per_minute = 0\n",
            fake_exe().display()
        ));
        aged(&sandbox, "acctA", 5);
        sandbox.set_behavior("acctA", "offline");
        let before = checks(&sandbox, "acctA");
        for minute in 1..=2 {
            for _ in 0..4 {
                let output = start(&sandbox, args);
                assert!(!output.contains("ok from"), "{args:?}: {output}");
            }
            assert_eq!(checks(&sandbox, "acctA"), before + minute, "{args:?}");
            dated(&sandbox, "acctA", "doubted_at", 61);
        }
        let account = status_of(&sandbox, "acctA");
        assert_eq!(account["signed_out_since"], Value::Null, "{args:?}");
        assert_eq!(account["rank"], 1, "{args:?}");
    }
}

#[test]
fn no_network_and_a_401_that_can_pass_take_no_account_out() {
    for &(cli, args) in STARTS {
        let behavior = if cli == "claude" {
            "unauthorized"
        } else {
            "offline"
        };
        let sandbox = sandbox(cli);
        sandbox.set_behavior("acctA", behavior);
        for age in [120, 700] {
            aged(&sandbox, "acctA", age);
            let output = start(&sandbox, args);
            assert!(!output.contains("ok from"), "{cli} {args:?}: {output}");
        }
        let account = status_of(&sandbox, "acctA");
        assert_eq!(account["signed_out_since"], Value::Null, "{cli} {args:?}");
        assert_eq!(account["rank"], 1, "{cli} {args:?}");
    }
}

#[test]
fn a_signed_out_account_is_asked_every_ten_minutes_and_comes_back_by_itself() {
    for &(cli, args) in STARTS {
        for behavior in ["signed-out", "revoked"] {
            let case = format!("{cli} {args:?} {behavior}");
            let sandbox = sandbox(cli);
            sandbox.set_behavior("acctA", behavior);
            start(&sandbox, args);
            start(&sandbox, args);

            aged(&sandbox, "acctA", 700);
            let before = checks(&sandbox, "acctA");
            for _ in 0..2 {
                let output = start(&sandbox, args);
                assert!(output.contains("ok from acctB"), "{case}: {output}");
            }
            assert_eq!(checks(&sandbox, "acctA"), before + 1, "{case}");

            // It was signed in with the CLI itself.
            sandbox.set_behavior("acctA", "ok");
            aged(&sandbox, "acctA", 700);
            let output = start(&sandbox, args);
            assert!(output.contains("ok from acctA"), "{case}: {output}");
            assert_eq!(
                status_of(&sandbox, "acctA")["signed_out_since"],
                Value::Null
            );
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_signed_out_antigravity_account_stays_out_while_its_quota_cannot_be_read() {
    let sandbox = sandbox("antigravity");
    sandbox.set_behavior("acctA", "signed-out");
    aged(&sandbox, "acctA", 700);
    status_of(&sandbox, "acctA");
    sandbox.set_behavior("acctA", "offline");
    for _ in 0..2 {
        aged(&sandbox, "acctA", 700);
        let account = status_of(&sandbox, "acctA");
        assert!(account["signed_out_since"].is_string());
    }
    run(&sandbox, &["account", "add", "antigravity", "acctA"], "");
    assert_eq!(status_of(&sandbox, "acctA")["rank"], 1);
}

/// It was signed in with the CLI itself, and a session shows that before the next check is due.
#[test]
fn a_usage_reading_brings_a_signed_out_account_back_at_once() {
    let codex = ["codex", "app-server"];
    let warning = include_str!("../fixtures/rate_limit_warning.json");
    let update = include_str!("../fixtures/codex_rate_limits_updated.json");
    let full = include_str!("../fixtures/codex_rate_limits_response_weekly_only.json");
    for (cli, args, reading) in [
        ("claude", &[][..], warning),
        ("codex", &codex[..], update),
        ("codex", &codex[..], full),
    ] {
        let sandbox = sandbox(cli);
        // With no account signed in, a start runs on the first one.
        for account in ["acctA", "acctB"] {
            let id = AccountId::new(account);
            let marked = sandbox.store().sign_out(&id, harness_switch::clock::now());
            assert!(marked.expect("sign out"));
        }
        sandbox.set_script("acctA", &[reading.trim_end().to_owned()]);
        start(&sandbox, args);
        let account = status_of(&sandbox, "acctA");
        assert_eq!(account["signed_out_since"], Value::Null, "{cli}: {reading}");
        assert_eq!(account["rank"], 1, "{cli}: {reading}");
        let log = sandbox.decision_log();
        assert_eq!(log.matches(" signed-in account=acctA").count(), 1, "{log}");
    }
}

/// Claude Code says on stdout that it has no sign-in, so a run that prints nothing failed for another reason.
#[test]
fn a_claude_print_run_that_fails_without_output_costs_no_check() {
    let sandbox = sandbox("claude");
    sandbox.set_behavior("acctA", "missing");
    let output = start(&sandbox, &[PRINT, &["--resume", SESSION]].concat());
    assert!(output.contains("No conversation found"), "{output}");
    assert_eq!(checks(&sandbox, "acctA"), 0);
}

#[test]
fn account_add_brings_a_signed_out_account_back_at_once() {
    for &(cli, args) in STARTS {
        let sandbox = sandbox(cli);
        sandbox.set_behavior("acctA", "signed-out");
        start(&sandbox, args);
        start(&sandbox, args);
        sandbox.set_behavior("acctA", "ok");
        run(&sandbox, &["account", "add", cli, "acctA"], "");
        let output = start(&sandbox, args);
        assert!(output.contains("ok from acctA"), "{cli} {args:?}: {output}");
    }
}

#[test]
fn with_every_account_signed_out_the_host_gets_the_clis_own_error() {
    for &(cli, args) in STARTS {
        let sandbox = sandbox(cli);
        for account in ["acctA", "acctB"] {
            sandbox.set_behavior(account, "signed-out");
        }
        let own = match args {
            [] | ["claude", ..] => "Not logged in · Please run /login",
            ["codex", "exec", ..] => "Error: Not logged in. Run `codex login`",
            ["codex", ..] => "401 Unauthorized: Missing bearer",
            [_, "acp"] => r#""message":"Authentication required""#,
            _ => "authentication failed or timed out",
        };
        for _ in 0..3 {
            let output = start(&sandbox, args);
            assert!(output.contains(own), "{cli} {args:?}: {output}");
        }
    }
}

/// The first account in line, with no sign-in yet.
const NEW: &str = "acct0";

/// Starts a session that has no account yet and returns the account it was sent to.
fn new_session(sandbox: &Sandbox, args: &[&str]) -> String {
    let picks = || {
        let log = sandbox.decision_log();
        let picks = log
            .lines()
            .filter_map(|line| line.split_once(" pick account="));
        picks
            .map(|(_, pick)| pick.split(' ').next().unwrap_or_default().to_owned())
            .collect::<Vec<_>>()
    };
    let before = picks().len();
    let input = match args {
        ["claude", "-p", "hi"] | ["codex", "exec", ..] => String::new(),
        ["codex", ..] => r#"{"id":2,"method":"turn/start","params":{}}"#.into(),
        _ => user_message("hi"),
    };
    run(sandbox, args, &format!("{input}\n"));
    let picks = picks();
    assert_eq!(picks.len(), before + 1, "{args:?}: {picks:?}");
    picks[before].clone()
}

/// An `account add` whose login page is open. A failed test closes it too.
struct OpenLogin {
    add: Running,
    done: std::path::PathBuf,
}

impl OpenLogin {
    fn start(sandbox: &Sandbox, account: &str) -> Self {
        let add = Running(
            sandbox
                .wrapper(&[])
                .args(["account", "add", sandbox.cli, account])
                .env("FAKE_LOGIN_OPEN", "1")
                .spawn()
                .expect("account add"),
        );
        let login = Self {
            add,
            done: sandbox.fake_dir.join("login-done"),
        };
        wait_until("login", || sandbox.fake_note("login.txt").contains(account));
        login
    }

    fn finish(&mut self) -> std::process::ExitStatus {
        fs::write(&self.done, "").expect("finish the login");
        self.add.wait().expect("add")
    }
}

fn wait_until(what: &str, done: impl Fn() -> bool) {
    let started = std::time::Instant::now();
    while !done() {
        assert!(started.elapsed() < crate::sandbox::TIMEOUT, "no {what}");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn an_account_whose_login_is_still_open_gets_no_session_until_it_finishes() {
    for (cli, args) in [
        ("claude", &["claude", "-p", "hi"][..]),
        (
            "claude",
            &[
                "claude",
                "-p",
                "--output-format=stream-json",
                "--input-format=stream-json",
            ],
        ),
        ("codex", &["codex", "exec", "--json", "hi"]),
        ("codex", &["codex", "app-server"]),
    ] {
        let sandbox = sandbox(cli);
        sandbox.set_behavior(NEW, "signed-out");
        let mut login = OpenLogin::start(&sandbox, NEW);

        for _ in 0..2 {
            assert_eq!(new_session(&sandbox, args), "acctA", "{args:?}");
        }
        let account = status_of(&sandbox, NEW);
        assert!(account["signed_out_since"].is_string(), "{args:?}");
        assert_eq!(account["rank"], Value::Null, "{args:?}");
        let table = run(&sandbox, &["status", cli], "");
        let hint =
            format!("signed out, account {NEW}: run `harness-switch account add {cli} {NEW}`");
        assert!(table.contains(&hint), "{args:?}: {table}");
        assert_eq!(checks(&sandbox, NEW), 1, "{args:?}");

        let still_open = login.add.try_wait().expect("add").is_none();
        assert!(still_open, "{args:?}");
        sandbox.set_behavior(NEW, "ok");
        assert!(login.finish().success());
        assert_eq!(new_session(&sandbox, args), NEW, "{args:?}");
        let account = status_of(&sandbox, NEW);
        assert_eq!(account["signed_out_since"], Value::Null, "{args:?}");
        assert_eq!(account["rank"], 1, "{args:?}");
    }
}

#[test]
fn a_login_that_was_given_up_leaves_the_account_out() {
    for cli in ["claude", "codex"] {
        let sandbox = sandbox(cli);
        sandbox.set_behavior(NEW, "signed-out");
        let add = sandbox
            .wrapper(&[])
            .args(["account", "add", cli, NEW])
            .env("FAKE_LOGIN_EXIT", "1")
            .status();
        assert_eq!(add.expect("account add").code(), Some(1));
        let account = status_of(&sandbox, NEW);
        assert!(account["signed_out_since"].is_string(), "{cli}");
        assert_eq!(status_of(&sandbox, "acctA")["rank"], 1, "{cli}");
    }
}

/// Its folder can be from before harness-switch noted a finished login. An account with no reading still counts as unused.
#[test]
fn a_signed_in_account_with_no_reading_stays_first_and_only_codex_rechecks_usage() {
    for (cli, args) in [
        ("claude", &["claude", "-p", "hi"][..]),
        ("codex", &["codex", "exec", "hi"]),
    ] {
        let sandbox = sandbox(cli);
        let home = sandbox.data.join("accounts").join(cli).join(NEW);
        fs::create_dir_all(home).expect("account folder");
        for _ in 0..2 {
            assert_eq!(new_session(&sandbox, args), NEW, "{cli}");
        }
        assert_eq!(checks(&sandbox, NEW), 1, "{cli}");
        aged(&sandbox, NEW, 700);
        assert_eq!(new_session(&sandbox, args), NEW, "{cli}");
        assert_eq!(checks(&sandbox, NEW), if cli == "codex" { 2 } else { 1 });
        assert_eq!(
            checks(&sandbox, "acctA"),
            0,
            "{cli}: `account add` saw its login finish"
        );
    }
}

#[test]
fn a_first_check_that_cannot_tell_keeps_the_account_in_and_is_repeated() {
    let sandbox = sandbox("codex");
    let home = sandbox.data.join("accounts/codex").join(NEW);
    fs::create_dir_all(home).expect("account folder");
    sandbox.set_behavior(NEW, "offline");
    let args = ["codex", "exec", "hi"];
    for _ in 0..2 {
        assert_eq!(new_session(&sandbox, &args), NEW);
    }
    assert_eq!(checks(&sandbox, NEW), 1);
    sandbox.set_behavior(NEW, "signed-out");
    aged(&sandbox, NEW, 700);
    assert_eq!(new_session(&sandbox, &args), "acctA");
}

#[test]
fn a_check_from_before_the_login_finished_does_not_take_the_account_out() {
    let sandbox = sandbox("claude");
    let home = sandbox.data.join("accounts/claude").join(NEW);
    fs::create_dir_all(home).expect("account folder");
    sandbox.set_behavior(NEW, "signed-out");
    let hold = sandbox.fake_dir.join(format!("{NEW}.hold"));
    fs::write(&hold, "").expect("hold the check");
    let mut status = Running(
        sandbox
            .wrapper(&[])
            .args(["status", "claude"])
            .stdout(Stdio::null())
            .spawn()
            .expect("status"),
    );
    wait_until("check", || checks(&sandbox, NEW) == 1);
    sandbox.set_behavior(NEW, "ok");
    run(&sandbox, &["account", "add", "claude", NEW], "");
    fs::remove_file(&hold).expect("release the check");
    assert!(status.wait().expect("status").success());
    assert_eq!(new_session(&sandbox, &["claude", "-p", "hi"]), NEW);
}

#[test]
fn a_start_goes_by_the_config_as_it_is_after_the_check() {
    let sandbox = sandbox("claude");
    let home = sandbox.data.join("accounts/claude").join(NEW);
    fs::create_dir_all(home).expect("account folder");
    sandbox.set_behavior(NEW, "signed-out");
    let hold = sandbox.fake_dir.join(format!("{NEW}.hold"));
    fs::write(&hold, "").expect("hold the check");
    let mut command = sandbox.wrapper(&[]);
    command.args(["claude", "-p", "hi"]).stdout(Stdio::piped());
    let start = Running(command.stdin(Stdio::null()).spawn().expect("start"));
    wait_until("check", || checks(&sandbox, NEW) == 1);
    let config = fs::read_to_string(&sandbox.config).expect("config");
    sandbox.write_raw_config(&format!("{config}[claude.accounts.acctA]\ncordon = true\n"));
    fs::remove_file(&hold).expect("release the check");
    let output = start.output();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.starts_with("acct=acctB\n"), "{text}");
}

/// The next start then asks again, as if the check had never begun.
#[cfg(target_os = "linux")]
#[test]
fn ending_the_wrapper_during_a_check_before_the_start_ends_the_check() {
    use crate::sandbox::Host;
    for (cli, args) in [
        ("claude", &["claude", "-p", "hi"][..]),
        ("codex", &["codex", "exec", "hi"]),
    ] {
        for end in [Host::kill_wrapper, |host: &mut Host| {
            host.terminate_wrapper()
        }] {
            let sandbox = sandbox(cli);
            let home = sandbox.data.join("accounts").join(cli).join(NEW);
            fs::create_dir_all(home).expect("account folder");
            let hold = sandbox.fake_dir.join(format!("{NEW}.hold"));
            fs::write(&hold, "").expect("hold the check");
            let mut command = sandbox.wrapper(&[]);
            command.args(args);
            let mut host = Host::start(command);
            wait_until("check", || {
                !sandbox.fake_note(&format!("{NEW}.held")).is_empty()
            });

            end(&mut host);
            let stopped = sandbox.stops_working(NEW);
            fs::remove_file(&hold).expect("release the check");
            assert!(stopped, "{cli}: the check goes on alone");
            assert_eq!(sandbox.fake_note(&format!("{NEW}.answered")), "", "{cli}");

            assert_eq!(new_session(&sandbox, args), NEW, "{cli}");
            assert_eq!(checks(&sandbox, NEW), 2, "{cli}");
        }
    }
}
