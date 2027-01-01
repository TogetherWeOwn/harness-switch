#[cfg(target_os = "linux")]
use std::fs;
#[cfg(target_os = "linux")]
use std::io::Write;
use std::process::{Output, Stdio};

use harness_switch::usage::{AccountId, UsageUpdate, Window};

use crate::sandbox::Sandbox;
#[cfg(target_os = "linux")]
use crate::sandbox::{Host, Running};

const FAR_RESET: i64 = 4_102_444_800;
const FAR_WEEK: i64 = 4_103_049_600;
const USAGE: &str = include_str!("../fixtures/antigravity_usage.json");

/// `run` with this on its stdin.
#[cfg(target_os = "linux")]
fn run_piped(sandbox: &Sandbox, args: &[&str], piped: &[u8]) -> Output {
    let mut wrapper = Running(
        sandbox
            .wrapper(&[])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .args(args)
            .spawn()
            .expect("run wrapper"),
    );
    let mut stdin = wrapper.stdin.take().expect("stdin");
    stdin.write_all(piped).expect("pipe the input");
    drop(stdin);
    wrapper.output()
}

fn run(sandbox: &Sandbox, args: &[&str]) -> Output {
    sandbox
        .wrapper(&[])
        .stderr(Stdio::piped())
        .args(args)
        .output()
        .expect("run wrapper")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn sandbox(name: &str) -> Sandbox {
    let sandbox = Sandbox::for_cli(name, "antigravity");
    sandbox.write_config(&["acctA", "acctB"]);
    sandbox
}

#[cfg(target_os = "linux")]
fn nearly_full(sandbox: &Sandbox, account: &str) {
    let update = UsageUpdate {
        windows: [("five_hour".to_owned(), Window::new(0.99, FAR_RESET))].into(),
        blocked_until: None,
    };
    sandbox
        .store()
        .update(
            &AccountId::new(account),
            update,
            harness_switch::clock::now(),
        )
        .expect("seed usage");
}

#[cfg(target_os = "linux")]
#[test]
fn launch_refreshes_usage_through_agy_and_starts_on_the_account_with_room() {
    let sandbox = sandbox("agy-pick");
    nearly_full(&sandbox, "acctA");
    let output = run(&sandbox, &["antigravity", "-p", "hi"]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert!(text(&output.stdout).starts_with("acct=acctB\n"));

    let usage = sandbox.usage_of("acctB");
    assert!((usage.windows["five_hour"].used - 0.42).abs() < 1e-9);
    assert_eq!(usage.windows["five_hour"].resets_at, FAR_RESET);
    assert!(
        sandbox.usage_of("acctA").windows["five_hour"].used > 0.98,
        "a fresh record is not asked again"
    );

    let args = sandbox.fake_note("acctB.args");
    assert_eq!(
        args.lines().collect::<Vec<_>>(),
        ["--app_data_dir=../../homes/acctB", "-p", "hi"]
    );
    assert_eq!(
        sandbox.fake_note("acctB.env"),
        "DBUS_SESSION_BUS_ADDRESS=disabled:"
    );
    assert!(sandbox.decision_log().contains("pick account=acctB"));
}

/// The clock was five hours ahead at the last reading, and acctA has run out since.
#[cfg(target_os = "linux")]
#[test]
fn a_reading_from_before_the_clock_was_set_back_is_asked_again() {
    let sandbox = sandbox("agy-clock-set-back");
    let ahead = harness_switch::clock::now() + 5 * 3600;
    for (account, resets_at) in [("acctA", FAR_WEEK), ("acctB", FAR_WEEK + 1)] {
        let update = UsageUpdate {
            windows: [("seven_day".to_owned(), Window::new(0.1, resets_at))].into(),
            blocked_until: None,
        };
        let id = AccountId::new(account);
        sandbox.store().update(&id, update, ahead).expect("reading");
    }
    sandbox.set_behavior("acctA", "spent");
    let output = run(&sandbox, &["agy", "-p", "hi"]);
    let log = sandbox.decision_log();
    assert!(text(&output.stdout).starts_with("acct=acctB\n"), "{log}");
}

/// `agy` sends the account's sign-in to the address in this variable.
#[cfg(target_os = "linux")]
#[test]
fn an_inherited_cloud_code_address_does_not_reach_an_added_account() {
    let sandbox = sandbox("agy-route");
    for args in [
        &["-p", "hi"] as &[&str],
        &["usage", "--json"],
        &["acp", "--gemini-dir", "profile"],
    ] {
        let output = sandbox
            .wrapper(&[])
            .env("CLOUD_CODE_URL", "http://127.0.0.1:9")
            .stdin(Stdio::null())
            .arg("antigravity")
            .args(args)
            .output()
            .expect("run wrapper");
        assert_eq!(output.status.code(), Some(0), "{args:?}");
        assert_eq!(
            sandbox.fake_note("acctA.env"),
            "DBUS_SESSION_BUS_ADDRESS=disabled:",
            "{args:?}"
        );
    }
}

const CONVERSATION: &str = "5f4f5ae2-9519-40ca-add4-f76886ed463d";
#[cfg(target_os = "linux")]
const LATER: &str = "7d1c0a52-90be-4f0e-8f0c-2b6f4e1f3a11";

/// What is piped into a print run is no request, also when it looks like the setup of `agy acp`. Here one id comes twice,
/// and the last line has a byte that is no UTF-8.
#[cfg(target_os = "linux")]
const PIPED: [&[u8]; 3] = [
    b"",
    b"notes for the prompt\n",
    b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1}}\n\
      {\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/set_mode\",\"params\":{}}\n\xe9",
];

#[cfg(target_os = "linux")]
#[test]
fn a_print_run_that_hits_its_limit_runs_nowhere_else_and_the_next_start_does() {
    let formats = [("stream-json", 2), ("json", 1)];
    let cases = PIPED
        .into_iter()
        .flat_map(|piped| formats.map(|it| (piped, it)));
    for (piped, (format, lines)) in cases {
        // `acting` prints the same bytes as `limited` and has done the work.
        let mut shown = Vec::new();
        for (behavior, work) in [("limited", 0), ("acting", 1), ("partway", 1)] {
            let sandbox = sandbox(&format!("agy-print-{format}"));
            sandbox.set_behavior("acctA", behavior);
            let start = |prompt, piped| {
                run_piped(
                    &sandbox,
                    &[
                        "agy",
                        "-p",
                        prompt,
                        "--output-format",
                        format,
                        "-r",
                        CONVERSATION,
                    ],
                    piped,
                )
            };
            let output = start("hi", piped);
            assert_eq!(output.status.code(), Some(1), "{output:?}");
            let stdout = text(&output.stdout);
            assert_eq!(stdout.matches("exhausted your quota").count(), 1);
            assert_eq!(stdout.lines().count(), lines, "{stdout}");
            assert!(text(&output.stderr).contains(CHECK_OUTCOME), "{output:?}");
            assert!(!sandbox.fake_note("acctB.args").contains("hi"));
            assert_eq!(sandbox.fake_note("acctA.acts").lines().count(), work);
            let got = fs::read(sandbox.fake_dir.join("acctA.stdin")).expect("input");
            assert_eq!(got, piped, "{}", got.escape_ascii());
            shown.push(stdout);
            let log = sandbox.decision_log();
            assert!(log.contains("account=acctA reason=may-have-run"), "{log}");
            assert_eq!(owner(&sandbox, CONVERSATION).as_deref(), Some("acctA"));

            // The account is known to be out, so the next start is on the other one.
            assert!(text(&start("next", b"").stdout).contains("ok from acctB"));
            assert_eq!(
                sandbox.fake_note("acctB.args").lines().collect::<Vec<_>>(),
                [
                    "--app_data_dir=../../homes/acctB",
                    "-p",
                    "next",
                    "--output-format",
                    format,
                    "-r",
                    CONVERSATION
                ]
            );
            let until = sandbox.usage_of("acctA").blocked_until;
            assert!(until.is_some_and(|until| until > harness_switch::clock::now()));
        }
        assert_eq!(shown[0], shown[1]);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn with_every_account_out_an_acp_session_stays_and_says_so_without_the_left_out_default() {
    let sandbox = Sandbox::for_cli("agy-all-out", "antigravity");
    let accounts = sandbox.data.join("accounts").join("antigravity");
    for name in ["acctA", "acctB"] {
        fs::create_dir_all(accounts.join(name)).expect("account home");
        sandbox.set_behavior(name, "limited");
    }
    fs::create_dir_all(sandbox.home.join(".gemini").join("antigravity-cli")).expect("default home");
    sandbox.write_raw_config(&format!(
        "[antigravity]\nbinary = '{}'\ndefault_account = false\n",
        crate::sandbox::fake_exe().display()
    ));
    let (mut host, errors) = acp_with_stderr(&sandbox);
    host.send(&about_the_session(r#""id":1,"method":"session/load""#));
    for id in [2, 3] {
        host.send(&prompt(&id.to_string()));
        host.read_until("the limit", |line| id_of(line) == id);
    }
    let (lines, status) = host.finish();
    assert_eq!(status.code(), Some(0), "{lines:#?}");
    let expected = [(1.into(), "ok"), (2.into(), "quota"), (3.into(), "quota")];
    assert_eq!(replies(&lines), expected, "{lines:#?}");
    let stderr = fs::read_to_string(errors).expect("stderr");
    assert!(
        stderr.contains("no other antigravity account can take this session"),
        "{stderr}"
    );
    let ran = ["acctA", "acctB"].map(|name| {
        let stdin = sandbox.fake_note(&format!("{name}.stdin"));
        stdin.matches("session/prompt").count()
    });
    assert_eq!(ran, [1, 1]);
    assert!(sandbox.fake_note("antigravity-cli.args").is_empty());
    assert!(sandbox.decision_log().contains("no-account-left"));
}

const PRINT: [&str; 5] = ["agy", "-p", "hi", "--output-format", "stream-json"];

#[cfg(target_os = "linux")]
fn make_stale(sandbox: &Sandbox, account: &str) {
    let file = sandbox.store().file(&AccountId::new(account));
    let mut record: serde_json::Value =
        serde_json::from_slice(&fs::read(&file).expect("record")).expect("json");
    record["updated_at"] = 1.into();
    fs::write(&file, record.to_string()).expect("write record");
}

#[cfg(target_os = "linux")]
#[test]
fn a_disabled_account_is_left_out_across_restarts_until_restored() {
    let sandbox = sandbox("agy-disabled");
    sandbox.set_behavior("acctA", "disabled");
    let first = run(&sandbox, &PRINT);
    assert_eq!(first.status.code(), Some(1), "{}", text(&first.stderr));
    let stdout = text(&first.stdout);
    assert!(stdout.contains("Terms of Service"), "{stdout}");
    let stderr = text(&first.stderr);
    assert!(stderr.contains(CHECK_OUTCOME), "{stderr}");
    assert!(
        stderr.contains("harness-switch account restore antigravity acctA"),
        "{stderr}"
    );

    nearly_full(&sandbox, "acctB");
    make_stale(&sandbox, "acctA");
    sandbox.set_behavior("acctA", "ok");
    fs::remove_file(sandbox.fake_dir.join("acctA.args")).expect("clear note");
    let later = run(&sandbox, &PRINT);
    assert!(text(&later.stdout).contains("ok from acctB"));
    assert!(sandbox.fake_note("acctA.args").is_empty());
    let status = text(&run(&sandbox, &["status", "antigravity"]).stdout);
    assert!(status.contains("provider-disabled"), "{status}");

    let restore = run(&sandbox, &["account", "restore", "antigravity", "acctA"]);
    assert_eq!(restore.status.code(), Some(0), "{}", text(&restore.stderr));
    let after = run(&sandbox, &PRINT);
    assert!(
        text(&after.stdout).contains("ok from acctA"),
        "{}",
        text(&after.stderr)
    );
    let log = sandbox.decision_log();
    assert!(log.contains("disabled account=acctA"), "{log}");
    assert!(log.contains("restore account=acctA"), "{log}");
}

#[cfg(target_os = "linux")]
#[test]
fn with_every_account_disabled_nothing_starts_and_the_error_says_so() {
    let sandbox = sandbox("agy-all-disabled");
    for name in ["acctA", "acctB"] {
        sandbox.set_behavior(name, "disabled");
    }
    for name in ["acctA", "acctB"] {
        let start = run(&sandbox, &PRINT);
        assert_eq!(start.status.code(), Some(1));
        assert_eq!(text(&start.stdout).matches("Terms of Service").count(), 1);
        fs::remove_file(sandbox.fake_dir.join(format!("{name}.args"))).expect("clear note");
    }
    let again = run(&sandbox, &PRINT);
    assert_eq!(again.status.code(), Some(1));
    let stderr = text(&again.stderr);
    assert!(
        stderr.contains(
            "no antigravity account takes new sessions (acctA disabled by its provider, acctB disabled by its provider)"
        ),
        "{stderr}"
    );
    assert!(sandbox.fake_note("acctA.args").is_empty());
    assert!(sandbox.fake_note("acctB.args").is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn an_agy_that_ignores_the_home_override_is_refused() {
    let sandbox = sandbox("agy-ignored");
    let output = sandbox
        .wrapper(&[])
        .env("FAKE_IGNORE_APP_DATA_DIR", "1")
        .stderr(Stdio::piped())
        .args(["antigravity", "-p", "hi"])
        .output()
        .expect("run wrapper");
    assert_eq!(output.status.code(), Some(1));
    assert!(
        text(&output.stderr).contains("ignores --app_data_dir"),
        "{}",
        text(&output.stderr)
    );
    assert!(sandbox.fake_note("acctA.args").is_empty());
    assert!(sandbox.fake_note("acctB.args").is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn account_add_signs_in_with_agy_shares_conversations_and_checks_the_sign_in() {
    let sandbox = Sandbox::for_cli("agy-account-add", "antigravity");
    sandbox.install_fake_as("agy");
    let output = run(&sandbox, &["account", "add", "antigravity", "work"]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert!(text(&output.stderr).contains("account work is signed in"));

    let home = sandbox
        .data
        .join("accounts")
        .join("antigravity")
        .join("work");
    let login = sandbox.fake_note("login.txt");
    assert!(
        login.contains(&format!("home={}", home.display())),
        "{login}"
    );
    assert!(sandbox.usage_of("work").windows.contains_key("seven_day"));

    let default = sandbox.home.join(".gemini").join("antigravity-cli");
    for dir in ["conversations", "brain"] {
        fs::write(default.join(dir).join("c.db"), b"").expect("write through shared dir");
        assert!(home.join(dir).join("c.db").exists(), "{dir}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn signing_in_again_runs_no_usage_check_on_an_account_the_user_disabled() {
    let sandbox = Sandbox::for_cli("agy-add-disabled", "antigravity");
    sandbox.install_fake_as("agy");
    let add = || run(&sandbox, &["account", "add", "antigravity", "work"]);
    add();
    assert!(sandbox.fake_note("work.args").contains("usage"));
    run(&sandbox, &["account", "disable", "antigravity", "work"]);

    let again = add();
    assert_eq!(again.status.code(), Some(0));
    assert!(!sandbox.fake_note("work.args").contains("usage"));
    assert!(
        text(&again.stderr).contains("harness-switch account enable antigravity work"),
        "sign-in names no `account enable`"
    );
    assert!(sandbox.usage_of("work").disabled_by_user);

    run(&sandbox, &["account", "enable", "antigravity", "work"]);
    add();
    assert!(sandbox.fake_note("work.args").contains("usage"));
}

/// `acctA` and `acctB`, added and signed in, with `acctA` first in line.
#[cfg(target_os = "linux")]
fn signed_in_pair(name: &str) -> Sandbox {
    let sandbox = Sandbox::for_cli(name, "antigravity");
    sandbox.install_fake_as("agy");
    sandbox.write_raw_config("[antigravity]\ndefault_account = false\nstrategy = 'fill-first'\n");
    for account in ["acctA", "acctB"] {
        run(&sandbox, &["account", "add", "antigravity", account]);
    }
    sandbox
}

#[cfg(target_os = "linux")]
fn start(sandbox: &Sandbox) -> String {
    let output = run(sandbox, &["antigravity", "-p", "hi"]);
    let stdout = text(&output.stdout);
    stdout.lines().next().unwrap_or_default().to_owned()
}

#[cfg(target_os = "linux")]
#[test]
fn the_first_start_after_a_sign_in_while_disabled_picks_on_a_new_reading() {
    for (behavior, login_exit, picked, used) in [
        ("spent", "0", "acct=acctB", 1.0),
        ("ok", "0", "acct=acctA", 0.42),
        ("spent", "130", "acct=acctB", 1.0),
    ] {
        let sandbox = signed_in_pair(&format!("agy-add-enable-{behavior}-{login_exit}"));
        sandbox.seed("acctA", &[("five_hour", 0.1, FAR_RESET)], None);
        run(&sandbox, &["account", "disable", "antigravity", "acctA"]);
        sandbox.set_behavior("acctA", behavior);
        let add = sandbox
            .wrapper(&[])
            .env("FAKE_LOGIN_EXIT", login_exit)
            .args(["account", "add", "antigravity", "acctA"])
            .status()
            .expect("run wrapper");
        assert_eq!(
            add.code().map(|code| code.to_string()).as_deref(),
            Some(login_exit)
        );
        let five_hour = || sandbox.usage_of("acctA").windows["five_hour"].used;
        assert!((five_hour() - 0.1).abs() < 1e-9, "no check while disabled");

        run(&sandbox, &["account", "enable", "antigravity", "acctA"]);
        assert_eq!(
            start(&sandbox),
            picked,
            "{behavior}, login exit {login_exit}"
        );
        assert!((five_hour() - used).abs() < 1e-9, "{behavior}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_failed_check_after_a_sign_in_while_disabled_keeps_the_limit_and_is_not_repeated() {
    let sandbox = signed_in_pair("agy-add-enable-failed");
    sandbox.seed("acctA", &[], Some(FAR_RESET));
    run(&sandbox, &["account", "disable", "antigravity", "acctA"]);
    sandbox.set_behavior("acctA", "offline");
    run(&sandbox, &["account", "add", "antigravity", "acctA"]);
    run(&sandbox, &["account", "enable", "antigravity", "acctA"]);

    let args = sandbox.fake_dir.join("acctA.args");
    assert_eq!(start(&sandbox), "acct=acctB");
    assert!(sandbox.fake_note("acctA.args").contains("usage"));
    assert_eq!(sandbox.usage_of("acctA").blocked_until, Some(FAR_RESET));
    fs::remove_file(&args).expect("clear note");
    assert_eq!(start(&sandbox), "acct=acctB");
    assert!(!args.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn a_failed_check_with_no_known_limit_leaves_the_last_reading_until_the_next_check() {
    let sandbox = signed_in_pair("agy-add-enable-failed-open");
    run(&sandbox, &["account", "disable", "antigravity", "acctA"]);
    sandbox.set_behavior("acctA", "offline");
    run(&sandbox, &["account", "add", "antigravity", "acctA"]);
    run(&sandbox, &["account", "enable", "antigravity", "acctA"]);
    assert_eq!(start(&sandbox), "acct=acctA");

    sandbox.set_behavior("acctA", "spent");
    assert_eq!(start(&sandbox), "acct=acctA", "the failed check counts");
    make_stale(&sandbox, "acctA");
    assert_eq!(start(&sandbox), "acct=acctB", "checked again once stale");
}

#[cfg(target_os = "linux")]
#[test]
fn an_account_disabled_by_both_is_checked_only_once_both_are_lifted_in_either_order() {
    const ENABLE: &str = "harness-switch account enable antigravity acctA";
    const RESTORE: &str = "harness-switch account restore antigravity acctA";
    for (first, then) in [("enable", "restore"), ("restore", "enable")] {
        let sandbox = signed_in_pair(&format!("agy-both-{first}"));
        let account = AccountId::new("acctA");
        sandbox
            .store()
            .disable(&account, harness_switch::clock::now())
            .expect("provider disable");
        let steps_named_by = |verb: &str| {
            let output = run(&sandbox, &["account", verb, "antigravity", "acctA"]);
            assert_eq!(output.status.code(), Some(0), "{verb}");
            let told = text(&output.stderr);
            [("enable", ENABLE), ("restore", RESTORE)]
                .into_iter()
                .filter_map(|(step, line)| told.contains(line).then_some(step))
                .collect::<Vec<_>>()
        };
        for verb in ["disable", "add"] {
            let steps = steps_named_by(verb);
            assert_eq!(steps, ["enable", "restore"], "after {verb}");
        }
        sandbox.set_behavior("acctA", "spent");
        let args = sandbox.fake_dir.join("acctA.args");
        fs::remove_file(&args).expect("clear note");

        assert_eq!(steps_named_by(first), [then], "after {first}");
        assert_eq!(start(&sandbox), "acct=acctB");
        assert!(!args.exists(), "still disabled after {first}");
        assert!(steps_named_by(then).is_empty(), "after {first}, {then}");
        assert_eq!(start(&sandbox), "acct=acctB", "{first}, then {then}");
        assert!(sandbox.fake_note("acctA.args").contains("usage"));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn account_add_says_so_when_the_sign_in_did_not_land() {
    let sandbox = Sandbox::for_cli("agy-account-signed-out", "antigravity");
    sandbox.install_fake_as("agy");
    sandbox.set_behavior("work", "signed-out");
    let output = run(&sandbox, &["account", "add", "antigravity", "work"]);
    assert!(
        text(&output.stderr).contains("reports no usage for account work"),
        "{}",
        text(&output.stderr)
    );
}

/// `agy acp`, and the file with what the wrapper says on stderr.
#[cfg(target_os = "linux")]
fn acp_with_stderr(sandbox: &Sandbox) -> (Host, std::path::PathBuf) {
    let path = sandbox.fake_dir.join("stderr");
    let errors = fs::File::create(&path).expect("stderr");
    let mut command = sandbox.wrapper(&[]);
    command.args(["agy", "acp"]).stderr(errors);
    (Host::start(command), path)
}

#[cfg(target_os = "linux")]
fn id_of(line: &str) -> serde_json::Value {
    serde_json::from_str::<serde_json::Value>(line).unwrap_or_default()["id"].clone()
}

#[cfg(target_os = "linux")]
#[test]
fn after_an_acp_turn_runs_out_or_is_disabled_the_next_one_runs_on_the_next_account_in_the_apps_folder()
 {
    for (behavior, error) in [
        ("limited", "exhausted your quota"),
        ("disabled", "Terms of Service"),
    ] {
        let sandbox = sandbox(&format!("agy-acp-{behavior}"));
        sandbox.set_behavior("acctA", behavior);
        let profile = sandbox.home.join("profile");
        let mut command = sandbox.wrapper(&[]);
        command
            .args(["agy", "acp", "--gemini-dir"])
            .arg(&profile)
            .args(["--app-data-dir", "antigravity-acp"]);
        let mut host = Host::start(command);
        let initialize =
            r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":1}}"#;
        host.send(initialize);
        host.send(
            r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":"/w","mcpServers":[]}}"#,
        );
        for id in [2, 3] {
            host.send(&prompt(&id.to_string()));
            host.read_until("an answer", |line| id_of(line) == id);
        }
        let (lines, status) = host.finish();

        assert_eq!(status.code(), Some(0), "{lines:#?}");
        let answers: Vec<_> = lines.iter().filter(|line| !id_of(line).is_null()).collect();
        let ids: Vec<_> = answers.iter().map(|line| id_of(line)).collect();
        assert_eq!(ids, [0, 1, 2, 3], "{lines:#?}");
        assert!(answers[2].contains(error), "{lines:#?}");
        assert!(answers[3].contains("end_turn"), "{lines:#?}");
        assert!(
            lines.iter().any(|line| line.contains("ok from acctB")),
            "{lines:#?}"
        );

        let b_stdin = sandbox.fake_note("acctB.stdin");
        let b_lines: Vec<_> = b_stdin.lines().collect();
        assert_eq!(b_lines.len(), 3, "{b_lines:#?}");
        assert_eq!(b_lines[0], initialize);
        let resume: serde_json::Value = serde_json::from_str(b_lines[1]).expect("json");
        assert_eq!(resume["method"], "session/resume");
        assert_eq!(resume["params"]["sessionId"], CONVERSATION);
        assert_eq!(resume["params"]["cwd"], "/w");
        assert_eq!(b_lines[2], prompt("3"));
        let profile = profile.display().to_string();
        assert_eq!(
            sandbox.fake_note("acctB.args").lines().collect::<Vec<_>>(),
            [
                "--app_data_dir=../../homes/acctB",
                "acp",
                "--gemini-dir",
                &profile
            ]
        );

        let log = sandbox.decision_log();
        assert!(
            log.contains(&format!(
                "switch from=acctA to=acctB session={CONVERSATION}"
            )),
            "{log}"
        );
        let usage = sandbox.usage_of("acctA");
        if behavior == "limited" {
            assert!(
                usage
                    .blocked_until
                    .is_some_and(|until| until > harness_switch::clock::now())
            );
        } else {
            assert!(usage.disabled_at.is_some(), "{usage:?}");
        }
    }
}

#[cfg(target_os = "linux")]
mod acp_first_open {
    use super::*;
    use harness_switch::{clock, sessions::Sessions};

    const INIT: &str =
        r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":1}}"#;
    const AUTH: &str =
        r#"{"jsonrpc":"2.0","id":3,"method":"authenticate","params":{"methodId":"test"}}"#;
    const LIST: &str = r#"{"jsonrpc":"2.0","id":3,"method":"session/list","params":{}}"#;
    const NEXT_LIST: &str = r#"{"jsonrpc":"2.0","id":4,"method":"session/list","params":{}}"#;

    fn load() -> String {
        about_the_session(r#""id":1,"method":"session/load""#)
    }

    fn start() -> (Sandbox, Sessions, Host) {
        let sandbox = sandbox("agy-first-open");
        nearly_full(&sandbox, "acctB");
        let sessions = Sessions::new(&sandbox.state, "antigravity");
        sessions
            .bind(CONVERSATION, &AccountId::new("acctB"), clock::now())
            .expect("bind");
        let (mut host, _) = acp_with_stderr(&sandbox);
        host.send(INIT);
        host.read_until("initialize", |line| id_of(line) == 0);
        (sandbox, sessions, host)
    }

    #[test]
    fn replays_authenticate_and_keeps_reading_the_replacement() {
        let (sandbox, _, mut host) = start();
        host.send(AUTH);
        host.send(&load());
        host.read_until("load", |line| id_of(line) == 1);
        host.send(&prompt("2"));
        let (lines, status) = host.finish();
        assert!(status.success(), "{lines:?}");
        assert!(
            lines.iter().any(|line| line.contains("ok from acctB")),
            "{lines:?}"
        );
        assert_eq!(lines.iter().filter(|line| id_of(line) == 3).count(), 1);
        assert_eq!(
            sandbox.fake_note("acctA.stdin").lines().collect::<Vec<_>>(),
            [INIT, AUTH]
        );
        assert_eq!(
            sandbox.fake_note("acctB.stdin").lines().collect::<Vec<_>>(),
            [INIT, AUTH, &load(), &prompt("2")]
        );
    }

    #[test]
    fn waits_for_a_slow_list() {
        let (sandbox, _, mut host) = start();
        sandbox.set_behavior("acctA", "slow-list");
        host.send(LIST);
        host.send(&load());
        host.read_until("the queued load", |line| id_of(line) == 1);
        let (lines, status) = host.finish();
        assert!(status.success(), "{lines:?}");
        assert_eq!(
            lines.iter().map(|line| id_of(line)).collect::<Vec<_>>(),
            [0, 3, 1]
        );
        assert_eq!(
            sandbox.fake_note("acctB.stdin").lines().collect::<Vec<_>>(),
            [INIT, &load()]
        );
    }

    #[test]
    fn host_eof_releases_the_queued_load_when_the_list_has_no_answer() {
        let (sandbox, _, mut host) = start();
        script(&sandbox, "acctA", &["1 ok", "", "3 ok"]);
        host.send(LIST);
        host.send(&load());

        let (lines, status) = host.finish();
        assert!(status.success(), "{lines:?}");
        assert_eq!(replies(&lines), [(0.into(), "ok"), (1.into(), "ok")]);
        assert_eq!(
            sandbox.fake_note("acctA.stdin").lines().collect::<Vec<_>>(),
            [INIT, LIST, &load()]
        );
        assert!(sandbox.fake_note("acctB.stdin").is_empty());
    }

    #[test]
    fn cancelling_a_list_unblocks_the_queued_load() {
        let (sandbox, _, mut host) = start();
        // After initialize, acctA answers the list only when it gets another line.
        script(&sandbox, "acctA", &["1 ok", "", "2 refused"]);
        let load = load();
        let prompt = prompt("2");
        let cancel = cancel("3");
        for line in [LIST, &load, &prompt, &cancel] {
            host.send(line);
        }

        host.read_until("the cancelled list", |line| id_of(line) == 3);
        host.read_until("the queued load", |line| id_of(line) == 1);
        let (lines, status) = host.finish();
        assert!(status.success(), "{lines:?}");
        assert_eq!(
            sandbox.fake_note("acctA.stdin").lines().collect::<Vec<_>>(),
            [INIT, LIST, &cancel]
        );
        assert_eq!(
            sandbox.fake_note("acctB.stdin").lines().collect::<Vec<_>>(),
            [INIT, &load, &prompt]
        );
    }

    #[test]
    fn a_cancelled_prompt_is_removed_before_returning_home() {
        let (sandbox, _, mut host) = start();
        script(&sandbox, "acctA", &["1 ok", "", "2 refused"]);
        // The list cancellation reaches acctA after the prompt and its cancellation have been queued.
        for line in [LIST, &load(), &prompt("2"), &cancel("2"), &cancel("3")] {
            host.send(line);
        }
        host.read_until("the queued load", |line| id_of(line) == 1);
        let (lines, status) = host.finish();
        assert!(status.success(), "{lines:?}");
        assert_eq!(stop_reasons(&lines), [(2.into(), "cancelled".to_owned())]);
        assert_eq!(
            sandbox.fake_note("acctA.stdin").lines().collect::<Vec<_>>(),
            [INIT, LIST, &cancel("3")]
        );
        assert_eq!(
            sandbox.fake_note("acctB.stdin").lines().collect::<Vec<_>>(),
            [INIT, &load()]
        );
    }

    fn large_prompt() -> String {
        let content = format!(r#"[{{"type":"text","text":"{}"}}]"#, "x".repeat(33 << 20));
        prompt("2").replace("[]", &content)
    }

    #[test]
    fn host_eof_after_cancelling_a_large_queued_prompt() {
        let (sandbox, _, mut host) = start();
        script(&sandbox, "acctA", &["1 ok", "", "3 ok", "", "4 cancelled"]);
        for line in [LIST, &load(), &large_prompt(), &cancel("2")] {
            host.send(line);
        }

        let (lines, status) = host.finish();
        assert!(status.success(), "{lines:?}");
        assert_eq!(
            lines.iter().map(|line| id_of(line)).collect::<Vec<_>>(),
            [0, 1, 2]
        );
        assert_eq!(stop_reasons(&lines), [(2.into(), "cancelled".to_owned())]);
        assert!(sandbox.fake_note("acctB.stdin").is_empty());
    }

    #[test]
    fn full_first_open_queue_releases_an_ordinary_request_at_eof() {
        let (sandbox, _, mut host) = start();
        script(
            &sandbox,
            "acctA",
            &["1 ok", "", "3 ok", "", "4 cancelled", "6 ok"],
        );
        host.send_all_and_close(vec![
            LIST.to_owned(),
            load(),
            large_prompt(),
            cancel("2"),
            NEXT_LIST.to_owned(),
        ]);

        let (lines, status) = host.wait();
        assert!(status.success(), "{lines:?}");
        assert_eq!(
            lines.iter().map(|line| id_of(line)).collect::<Vec<_>>(),
            [0, 1, 2, 4]
        );
        assert_eq!(stop_reasons(&lines), [(2.into(), "cancelled".to_owned())]);
        assert!(sandbox.fake_note("acctB.stdin").is_empty());
    }

    #[test]
    fn full_first_open_queue_releases_a_list_cancel_behind_an_ordinary_request() {
        let (sandbox, _, mut host) = start();
        script(
            &sandbox,
            "acctA",
            &["1 ok", "", "3 ok", "", "4 cancelled", "6 ok", "2 refused"],
        );
        for line in [
            LIST,
            &load(),
            &large_prompt(),
            &cancel("2"),
            NEXT_LIST,
            &cancel("3"),
        ] {
            host.send(line);
        }

        host.read_until("the list cancellation with stdin still open", |line| {
            id_of(line) == 3
        });
        let (lines, status) = host.finish();
        assert!(status.success(), "{lines:?}");
        assert_eq!(
            lines.iter().map(|line| id_of(line)).collect::<Vec<_>>(),
            [0, 1, 2, 4, 3]
        );
        assert_eq!(stop_reasons(&lines), [(2.into(), "cancelled".to_owned())]);
        assert_eq!(
            sandbox.fake_note("acctA.stdin").lines().last(),
            Some(cancel("3").as_str())
        );
        assert!(sandbox.fake_note("acctB.stdin").is_empty());
    }

    #[test]
    fn full_first_open_queue_releases_a_second_queued_prompt_cancel_at_eof() {
        let (sandbox, _, mut host) = start();
        script(
            &sandbox,
            "acctA",
            &["1 ok", "", "3 ok", "", "", "4 cancelled"],
        );
        let cancel = cancel("2");
        // The first cancel fills the 32 MiB allowance, including its newline.
        let mut padded = cancel.clone().into_bytes();
        padded.resize((32 << 20) - 1, b' ');
        host.send_all_and_close(vec![
            LIST.to_owned(),
            load(),
            large_prompt(),
            String::from_utf8(padded).expect("padded cancel"),
            cancel.clone(),
        ]);

        let (lines, status) = host.wait();
        assert!(status.success(), "{lines:?}");
        assert_eq!(
            lines.iter().map(|line| id_of(line)).collect::<Vec<_>>(),
            [0, 1, 2]
        );
        assert_eq!(stop_reasons(&lines), [(2.into(), "cancelled".to_owned())]);
        let input = sandbox.fake_note("acctA.stdin");
        let mut tail = input.lines().skip(4);
        assert_eq!(tail.next().map(str::trim_end), Some(cancel.as_str()));
        assert_eq!(tail.next(), Some(cancel.as_str()));
        assert!(tail.next().is_none());
        assert!(sandbox.fake_note("acctB.stdin").is_empty());
    }

    #[test]
    fn cancelling_a_list_unblocks_the_queued_load_after_a_large_prompt() {
        let (sandbox, _, mut host) = start();
        script(&sandbox, "acctA", &["1 ok", "", "2 refused"]);
        let prompt = large_prompt();
        for line in [LIST, &load(), &prompt, &cancel("3")] {
            host.send(line);
        }

        host.read_until("the cancelled list after a large prompt", |line| {
            id_of(line) == 3
        });
        host.read_until("the queued load", |line| id_of(line) == 1);
        host.read_until("the large prompt's answer", |line| id_of(line) == 2);
        let (lines, status) = host.finish();
        assert!(status.success(), "{lines:?}");
        assert_eq!(
            sandbox.fake_note("acctA.stdin").lines().collect::<Vec<_>>(),
            [INIT, LIST, &cancel("3")]
        );
        assert!(lines.iter().any(|line| line.contains("ok from acctB")));
    }

    #[test]
    fn unbound_load_can_finish_before_a_list() {
        let sandbox = sandbox("agy-unbound");
        nearly_full(&sandbox, "acctB");
        script(&sandbox, "acctA", &["", "2 ok, 1 ok"]);
        let (mut host, _) = acp_with_stderr(&sandbox);
        host.send(r#"{"jsonrpc":"2.0","id":3,"method":"session/list","params":{}}"#);
        host.send(&load());
        let (lines, status) = host.finish();
        assert!(status.success(), "{lines:?}");
        assert_eq!(
            lines.iter().map(|line| id_of(line)).collect::<Vec<_>>(),
            [1, 3]
        );
    }

    #[test]
    fn binding_error_stops_the_load() {
        check_error(true);
    }

    #[test]
    fn picker_error_stops_the_load() {
        check_error(false);
    }

    fn check_error(binding: bool) {
        let (sandbox, _, mut host) = start();
        if binding {
            fs::write(
                sandbox
                    .state
                    .join(format!("antigravity-sessions/{CONVERSATION}.json")),
                "{",
            )
            .expect("bad binding");
        } else {
            sandbox.write_raw_config("[");
            script(&sandbox, "acctA", &["1 ok", "", "2 refused"]);
            host.send(LIST);
        }
        host.send(&load());
        if !binding {
            host.send(&prompt("2"));
            host.send(&cancel("2"));
            host.send(r#"{"jsonrpc":"2.0","id":4,"method":"session/list","params":{}}"#);
            host.send(&cancel("3"));
            host.read_until("the list cancellation", |line| id_of(line) == 3);
        }
        let (lines, status) = host.finish();
        assert!(!status.success(), "{lines:?}");
        let input = sandbox.fake_note("acctA.stdin");
        let ids: Vec<_> = lines.iter().map(|line| id_of(line)).collect();
        if binding {
            assert_eq!(input.trim(), INIT);
            assert_eq!(ids, [0, 1], "{lines:?}");
        } else {
            assert_eq!(
                input.lines().collect::<Vec<_>>(),
                [INIT, LIST, &cancel("3")]
            );
            assert_eq!(ids, [0, 3, 1, 2, 4], "{lines:?}");
            assert_eq!(stop_reasons(&lines), [(2.into(), "cancelled".to_owned())]);
            assert!(replies(&lines).contains(&(4.into(), "unsent")), "{lines:?}");
        }
        assert!(replies(&lines).contains(&(1.into(), "unsent")), "{lines:?}");
        assert!(
            sandbox
                .fake_note("stderr")
                .contains(if binding { "binding" } else { "pick" })
        );
    }

    #[test]
    fn command_preparation_failure_keeps_the_initialized_fallback() {
        let sandbox = Sandbox::for_cli("agy-first-open-prepare-error", "antigravity");
        sandbox.write_config(&["acctB"]);
        sandbox.install_fake_as("agy");
        let default = sandbox.home.join(".gemini/antigravity-cli");
        fs::create_dir_all(&default).expect("default home");
        sandbox.write_raw_config(&format!(
            "[antigravity]\nhomes = ['{}', '{}']\n",
            default.display(),
            sandbox.home_of("acctB").display()
        ));
        sandbox.seed("antigravity-cli", &[("five_hour", 0.1, FAR_RESET)], None);
        nearly_full(&sandbox, "acctB");
        Sessions::new(&sandbox.state, "antigravity")
            .bind(CONVERSATION, &AccountId::new("acctB"), clock::now())
            .expect("bind");
        let errors = sandbox.fake_dir.join("stderr");
        let mut command = sandbox.wrapper(&[]);
        command
            .args(["agy", "acp"])
            .env("FAKE_IGNORE_APP_DATA_DIR", "1")
            .stderr(fs::File::create(errors).expect("stderr"));
        let mut host = Host::start(command);
        host.send(INIT);
        host.read_until("initialize on fallback", |line| id_of(line) == 0);
        host.send(&load());
        host.read_until("load on fallback", |line| id_of(line) == 1);
        host.send(&prompt("2"));
        let (lines, status) = host.finish();

        assert!(status.success(), "{lines:?}");
        assert_eq!(
            replies(&lines),
            [(0.into(), "ok"), (1.into(), "ok"), (2.into(), "ok")]
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("ok from antigravity-cli"))
        );
        assert_eq!(
            sandbox
                .fake_note("antigravity-cli.stdin")
                .lines()
                .collect::<Vec<_>>(),
            [INIT, &load(), &prompt("2")]
        );
        assert!(sandbox.fake_note("acctB.stdin").is_empty());
        let stderr = sandbox.fake_note("stderr");
        assert!(
            stderr.contains("cannot return to the agy acp home account"),
            "{stderr}"
        );
        assert!(stderr.contains("ignores --app_data_dir"), "{stderr}");
    }

    #[test]
    fn fallback_restart_counts_until_prompted() {
        let (sandbox, sessions, mut host) = start();
        // Exceed Linux's per-argument limit for the bound account's --app_data_dir only.
        sandbox.write_raw_config(&format!(
            r#"[antigravity]
homes = ['{}', "/{}/acctB"]
"#,
            sandbox.home_of("acctA").display(),
            "x".repeat(2_100_000)
        ));
        host.send(&load());
        host.read_until("load on fallback", |line| id_of(line) == 1);
        assert!(
            sandbox
                .fake_note("stderr")
                .contains("cannot return to the agy acp home account"),
            "{}",
            sandbox.fake_note("stderr")
        );
        assert_eq!(
            sandbox.fake_note("acctA.stdin").lines().collect::<Vec<_>>(),
            [INIT, &load()]
        );
        assert!(
            sessions
                .pending_until(clock::now())
                .contains_key(&AccountId::new("acctA"))
        );
        host.send(&prompt("2"));
        host.read_until("fallback prompt", |line| id_of(line) == 2);
        assert!(sessions.pending_until(clock::now()).is_empty());
        assert_eq!(
            sessions
                .recent_starts(clock::now())
                .get(&AccountId::new("acctA")),
            Some(&1)
        );
        assert!(host.finish().1.success());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn acp_load_returns_to_the_account_that_answered() {
    check_acp_home("session/load", false);
}

#[cfg(target_os = "linux")]
#[test]
fn acp_resume_returns_home_after_pipelined_initialize_and_list() {
    check_acp_home("session/resume", true);
}

#[cfg(target_os = "linux")]
#[test]
fn acp_load_succeeds_when_the_home_account_refuses_initialization() {
    let sandbox = sandbox("agy-acp-refused-home");
    let initialize =
        r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":1}}"#;
    let load = about_the_session(r#""id":1,"method":"session/load""#);
    let ask = prompt("2");

    let (mut host, _) = acp_with_stderr(&sandbox);
    host.send(&load);
    host.read_until("the first load", |line| id_of(line) == 1);
    host.send(&ask);
    host.read_until("the first prompt's answer", |line| id_of(line) == 2);
    assert!(host.finish().1.success());
    assert_eq!(owner(&sandbox, CONVERSATION).as_deref(), Some("acctA"));

    nearly_full(&sandbox, "acctA");
    sandbox.seed("acctB", &[("five_hour", 0.1, FAR_RESET)], None);
    sandbox.set_behavior("acctA", "scripted");
    sandbox.set_script("acctA", &["1 refused".to_owned()]);

    let (mut host, stderr) = acp_with_stderr(&sandbox);
    host.send(initialize);
    host.read_until("initialization on acctB", |line| id_of(line) == 0);
    host.send(&load);
    let (lines, status) = host.finish();
    assert!(
        status.success(),
        "{lines:#?}\n{}",
        fs::read_to_string(stderr).unwrap_or_default()
    );
    assert_eq!(replies(&lines), vec![(0.into(), "ok"), (1.into(), "ok")]);
    assert_eq!(
        sandbox.fake_note("acctB.stdin").lines().collect::<Vec<_>>(),
        [initialize, load.as_str()]
    );
    assert_eq!(owner(&sandbox, CONVERSATION).as_deref(), Some("acctA"));
}

#[cfg(target_os = "linux")]
fn check_acp_home(method: &str, list_first: bool) {
    let initialize =
        r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":1}}"#;
    let list = r#"{"jsonrpc":"2.0","id":3,"method":"session/list","params":{"cwd":"/w"}}"#;
    let open = |method: &str| {
        format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"{method}","params":{{"sessionId":"{CONVERSATION}","cwd":"/w","mcpServers":[]}}}}"#
        )
    };
    let sandbox = sandbox("agy-acp-home");
    nearly_full(&sandbox, "acctB");
    let turn = |opens: &str, list_first: bool| {
        let (mut host, _) = acp_with_stderr(&sandbox);
        host.send(initialize);
        if list_first {
            host.send(list);
        } else {
            host.read_until("initialize", |line| id_of(line) == 0);
        }
        host.send(&open(opens));
        host.read_until("the open's answer", |line| id_of(line) == 1);
        host.send(&prompt("2"));
        host.read_until("the prompt's answer", |line| id_of(line) == 2);
        let (lines, status) = host.finish();
        assert_eq!(status.code(), Some(0), "{lines:#?}");
        for id in 0..(if list_first { 4 } else { 3 }) {
            assert_eq!(lines.iter().filter(|line| id_of(line) == id).count(), 1);
        }
        assert!(
            lines.iter().any(|line| line.contains("ok from acctA")),
            "{opens}: {lines:#?}"
        );
        assert_eq!(owner(&sandbox, CONVERSATION).as_deref(), Some("acctA"));
    };
    turn("session/load", false);

    nearly_full(&sandbox, "acctA");
    sandbox.seed("acctB", &[("five_hour", 0.1, FAR_RESET)], None);
    let before = sandbox.fake_note("acctA.stdin");
    turn(method, list_first);
    let input = sandbox.fake_note("acctB.stdin");
    let expected = if list_first {
        vec![initialize, list]
    } else {
        vec![initialize]
    };
    assert_eq!(input.lines().collect::<Vec<_>>(), expected);
    let input = sandbox.fake_note("acctA.stdin");
    let input = input.strip_prefix(&before).expect("recorded input");
    assert_eq!(
        input.lines().collect::<Vec<_>>(),
        [initialize, &open(method), &prompt("2")]
    );
}

#[cfg(target_os = "linux")]
#[test]
fn an_acp_chat_does_not_move_the_process_away_from_an_open_chat() {
    let sandbox = sandbox("agy-acp-second-chat");
    let (mut host, _) = acp_with_stderr(&sandbox);
    host.send(&about_the_session(r#""id":1,"method":"session/load""#));
    host.read_until("the first load", |line| id_of(line) == 1);
    host.send(&prompt("2"));
    host.read_until("the first answer", |line| id_of(line) == 2);
    let (lines, status) = host.finish();
    assert_eq!(status.code(), Some(0), "{lines:#?}");
    assert_eq!(owner(&sandbox, CONVERSATION).as_deref(), Some("acctA"));

    nearly_full(&sandbox, "acctA");
    sandbox.seed("acctB", &[("five_hour", 0.1, FAR_RESET)], None);
    let (mut host, _) = acp_with_stderr(&sandbox);
    let load = |id, session| {
        about_the_session(&format!(r#""id":{id},"method":"session/load""#))
            .replace(CONVERSATION, session)
    };
    host.send(&load(1, LATER));
    host.read_until("a different chat's load", |line| id_of(line) == 1);
    host.send(&load(2, CONVERSATION));
    host.read_until("the bound chat's load", |line| id_of(line) == 2);
    assert_eq!(owner(&sandbox, CONVERSATION).as_deref(), Some("acctA"));
    host.send(&prompt("3"));
    host.read_until("the bound chat's answer", |line| id_of(line) == 3);
    let (lines, status) = host.finish();
    assert_eq!(status.code(), Some(0), "{lines:#?}");
    assert!(
        lines.iter().any(|line| line.contains("ok from acctB")),
        "{lines:#?}"
    );
    assert_eq!(owner(&sandbox, CONVERSATION).as_deref(), Some("acctB"));
}

#[cfg(target_os = "linux")]
#[test]
fn a_loaded_acp_session_moves_and_can_go_back() {
    let sandbox = sandbox("agy-acp-loaded");
    sandbox.set_behavior("acctA", "limited");
    let mut command = sandbox.wrapper(&[]);
    command.args(["agy", "acp"]);
    let mut host = Host::start(command);
    // The CLI refuses the second one, so the first session stays the open one.
    for (id, session) in [(0, CONVERSATION), (1, "gone")] {
        host.send(&format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"session/load","params":{{"sessionId":"{session}","cwd":"/w","mcpServers":[]}}}}"#
        ));
    }
    let mut turn = |id: u32, expected: &str| {
        host.send(&format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"session/prompt","params":{{"sessionId":"{CONVERSATION}","prompt":[]}}}}"#
        ));
        host.read_until("the prompt's answer", |line| id_of(line) == id);
        let seen = &host.seen;
        assert!(seen.iter().any(|line| line.contains(expected)), "{seen:#?}");
    };
    turn(2, "exhausted your quota");
    turn(3, "ok from acctB");
    let b_stdin = sandbox.fake_note("acctB.stdin");
    assert!(
        b_stdin.contains("session/resume") && !b_stdin.contains("gone"),
        "{b_stdin}"
    );

    sandbox.seed("acctA", &[], Some(1));
    sandbox.set_behavior("acctA", "ok");
    sandbox.set_behavior("acctB", "limited");
    turn(4, "exhausted your quota");
    turn(5, "ok from acctA");
}

#[cfg(target_os = "linux")]
#[test]
fn an_acp_session_the_next_account_cannot_resume_keeps_its_owner_and_ends_with_the_limit() {
    const OTHER: &str = "0b0e2f7c-3c1d-4b43-9a57-1f0a5c2f9d11";
    // The old account never answers the load `open`, so the host gets the new account's refusal, after the limit. In the last case the new
    // account can resume the first session, but the prompt is for the other one.
    for (loads, next, prompted) in [
        (vec![(1.into(), CONVERSATION)], "refusing", CONVERSATION),
        (
            vec![("open".into(), CONVERSATION)],
            "refusing",
            CONVERSATION,
        ),
        (
            vec![(1.into(), CONVERSATION), ("open".into(), OTHER)],
            "ok",
            OTHER,
        ),
    ] {
        let sandbox = sandbox("agy-acp-refused");
        sandbox.set_behavior("acctA", "limited");
        sandbox.set_behavior("acctB", next);
        let mut command = sandbox.wrapper(&[]);
        command.args(["agy", "acp"]);
        let mut host = Host::start(command);
        let owner = || {
            harness_switch::sessions::Sessions::new(&sandbox.state, "antigravity")
                .get(CONVERSATION)
                .map(|binding| binding.account.to_string())
        };
        let mut answered = Vec::new();
        let mut bound = None;
        for (id, session) in loads {
            // As in the ACP schema, the answer names no session.
            host.send(&format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"session/load","params":{{"sessionId":"{session}","cwd":"/w","mcpServers":[]}}}}"#
            ));
            if id == 1 {
                host.read_until("the load's answer", |line| id_of(line) == 1);
                bound = Some("acctA");
            }
            answered.push((id, false));
        }
        assert_eq!(owner().as_deref(), bound);
        host.send(&format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{{"sessionId":"{prompted}","prompt":[]}}}}"#
        ));
        host.read_until("the prompt's answer", |line| id_of(line) == 2);
        let limit = usize::from(bound.is_some());
        answered.insert(limit, (2.into(), true));
        let (lines, status) = host.finish();
        assert_eq!(status.code(), Some(1), "{lines:#?}");
        let answers: Vec<_> = lines
            .iter()
            .filter(|line| !id_of(line).is_null())
            .map(|line| (id_of(line), line.contains("exhausted your quota")))
            .collect();
        assert_eq!(answers, answered, "{lines:#?}");
        assert!(!sandbox.fake_note("acctB.stdin").contains("session/prompt"));
        assert_eq!(owner().as_deref(), bound);
    }
}

#[cfg(target_os = "linux")]
fn prompt(id: &str) -> String {
    format!(
        r#"{{"jsonrpc":"2.0","id":{id},"method":"session/prompt","params":{{"sessionId":"{CONVERSATION}","prompt":[]}}}}"#
    )
}

#[cfg(target_os = "linux")]
#[test]
fn a_refused_request_with_the_id_of_the_load_does_not_close_the_acp_session() {
    let sandbox = sandbox("agy-acp-used-id");
    sandbox.write_config(&["acctA", "acctB", "acctC"]);
    sandbox.set_behavior("acctA", "limited");
    let mut command = sandbox.wrapper(&[]);
    command.args(["agy", "acp"]);
    let mut host = Host::start(command);
    host.send(&format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"session/load","params":{{"sessionId":"{CONVERSATION}","cwd":"/w","mcpServers":[]}}}}"#
    ));
    host.read_until("the load's answer", |line| id_of(line) == 1);
    host.send(&prompt("2"));
    host.read_until("the first prompt's answer", |line| id_of(line) == 2);
    host.send(r#"{"jsonrpc":"2.0","id":1,"method":"unknown","params":{}}"#);
    host.read_until("the refusal", |line| id_of(line) == 1);
    sandbox.set_behavior("acctB", "limited");
    for id in [3, 4] {
        host.send(&prompt(&id.to_string()));
        host.read_until("an answer", |line| id_of(line) == id);
    }
    let (lines, status) = host.finish();

    assert_eq!(status.code(), Some(0), "{lines:#?}");
    assert!(lines.iter().any(|line| line.contains("ok from acctC")));
    let c_stdin = sandbox.fake_note("acctC.stdin");
    let requests: Vec<_> = c_stdin.lines().map(id_of).collect();
    assert_eq!(requests, [1, 4], "{c_stdin}");
    assert!(c_stdin.contains("session/resume"), "{c_stdin}");
}

/// How a reply ends the request: `ok`, `quota`, or, when the wrapper says that no CLI is left to answer it, `unsent` if
/// none got it and `lost` if it may have run.
#[cfg(target_os = "linux")]
fn replies(lines: &[String]) -> Vec<(serde_json::Value, &'static str)> {
    let kind = |line: &str| match line {
        line if line.contains("so this request did not run") => "unsent",
        line if line.contains("harness-switch") => "lost",
        line if line.contains("exhausted your quota") => "quota",
        line if line.contains("error") => "refused",
        _ => "ok",
    };
    let answers = lines.iter().filter(|line| !id_of(line).is_null());
    answers.map(|line| (id_of(line), kind(line))).collect()
}

#[cfg(target_os = "linux")]
fn owner(sandbox: &Sandbox, session: &str) -> Option<String> {
    let binding =
        harness_switch::sessions::Sessions::new(&sandbox.state, "antigravity").get(session);
    binding.map(|binding| binding.account.to_string())
}

#[cfg(target_os = "linux")]
#[test]
fn an_ordinary_acp_request_gets_one_reply_and_runs_once_wherever_the_session_goes() {
    let list = |id: &str| {
        format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"session/list","params":{{}}}}"#)
    };
    let load = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"session/load","params":{{"sessionId":"{CONVERSATION}","cwd":"/w","mcpServers":[]}}}}"#
    );
    let new =
        r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":"/w","mcpServers":[]}}"#;
    let moved = [
        (1.into(), "ok"),
        (1.into(), "quota"),
        ("open".into(), "lost"),
    ];
    let moved_twice = [
        (1.into(), "quota"),
        ("open too".into(), "lost"),
        (serde_json::json!(2), "ok"),
    ];
    for opening in [&load, new] {
        for (next, expected, last, code) in [
            ("limited", [&moved[..], &moved_twice].concat(), "acctC", 0),
            ("refusing", moved.to_vec(), "acctA", 1),
            ("full", moved[..2].to_vec(), "acctA", 0),
        ] {
            let sandbox = sandbox("agy-acp-ordinary");
            sandbox.write_config(&["acctA", "acctB", "acctC"]);
            sandbox.set_behavior("acctA", "limited");
            sandbox.set_behavior("acctB", next);
            if next == "full" {
                sandbox.seed("acctB", &[], Some(FAR_RESET));
                sandbox.seed("acctC", &[], Some(FAR_RESET));
            }
            let mut command = sandbox.wrapper(&[]);
            command.args(["agy", "acp"]);
            let mut host = Host::start(command);
            host.send(opening);
            host.read_until("the session", |line| id_of(line) == 1);
            // Each account that is `limited` leaves one of these without an answer. The id 1 is free again.
            let mut lists = 0;
            for open in &["\"open\"", "\"open too\""][..if next == "limited" { 2 } else { 1 }] {
                host.send(&list(open));
                host.send(&list("1"));
                host.read_until("the quota error", |line| id_of(line) == 1);
                lists += 2;
            }
            if next == "limited" {
                host.send(&prompt("2"));
                host.read_until("the prompt's answer", |line| id_of(line) == 2);
            }
            let (lines, status) = host.finish();

            assert_eq!(status.code(), Some(code), "{lines:#?}");
            assert_eq!(replies(&lines), expected, "{next} {lines:#?}");
            let ran = |account: &str| {
                let stdin = sandbox.fake_note(&format!("{account}.stdin"));
                stdin.matches("session/list").count()
            };
            assert_eq!(ran("acctA") + ran("acctB") + ran("acctC"), lists);
            assert_eq!(owner(&sandbox, CONVERSATION).as_deref(), Some(last));
        }
    }
}

#[cfg(target_os = "linux")]
fn script(sandbox: &Sandbox, account: &str, lines: &[&str]) {
    sandbox.set_behavior(account, "scripted");
    sandbox.set_script(account, &[lines.join("\n")]);
}

#[cfg(target_os = "linux")]
const MODE: &str = "session/set_mode";
#[cfg(target_os = "linux")]
const PROMPT: &str = "session/prompt";
#[cfg(target_os = "linux")]
const NEW: &str = "session/new";

/// `acctA` accepts requests 1 to 3, the third for a model. It leaves 4 open and answers 5, a `method`, with the quota
/// error. Each account in `later` opens the session at once, and has a script from the end of its setup on. If the first has
/// two lines, the host cancels 5 in between. The host closes its input right after its last line and gets the replies to 4 and 5 in the order of `end`,
/// also when it uses the ids of 1 and 3 again for them. Only a `code` of 1 tells of a move that failed.
#[cfg(target_os = "linux")]
fn check_replies(method: &str, later: &[&[&str]], end: [&str; 2], code: i32) {
    for ids in [[1, 2, 3, 4, 5], [1, 2, 3, 1, 3]] {
        let sandbox = sandbox("agy-acp-replies");
        sandbox.write_config(&["acctA", "acctB", "acctC"]);
        script(&sandbox, "acctA", &["1 ok", "2 ok", "3 ok", "", "5 quota"]);
        // A later account gets a prompt only after its setup.
        let setup = if method == PROMPT { 4 } else { 5 };
        for (account, lines) in ["acctB", "acctC"].into_iter().zip(later) {
            let mut before = vec![""; setup - 1];
            before[1] = "2 ok";
            script(&sandbox, account, &[&before, *lines].concat());
        }
        let mut command = sandbox.wrapper(&[]);
        command.args(["agy", "acp"]);
        let mut host = Host::start(command);
        let first = ["initialize", "session/load", "session/set_model"];
        let methods = [&first[..], &["authenticate", method]].concat();
        for (id, method) in ids.into_iter().zip(methods) {
            host.send(&format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{{"sessionId":"{CONVERSATION}"}}}}"#
            ));
            if first.contains(&method) {
                host.read_until("the first account", |line| id_of(line) == id);
            }
        }
        if setup == 5 && later[0].len() == 2 {
            host.read_until("the reply to 4", |line| id_of(line) == ids[3]);
            host.send(&cancel(&ids[4].to_string()));
        }
        let (lines, status) = host.finish();

        let replied = ["1 ok", "2 ok", "3 ok", end[0], end[1]].map(|reply| {
            let (number, end) = reply.split_once(' ').expect("a number and an end");
            let number: usize = number.parse().expect("a number");
            (ids[number - 1].into(), end)
        });
        let case = format!("{method} {later:?} {ids:?} {lines:#?}");
        assert_eq!(replies(&lines), replied, "{case}");
        assert_eq!(lines.len(), replied.len(), "{case}");
        assert_eq!(status.code(), Some(code), "{case}");
        let failed = sandbox.decision_log().contains("resume-failed");
        assert_eq!(failed, code == 1, "{case}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_limit_answers_an_acp_request_only_if_the_account_that_fails_its_setup_did_not() {
    for (method, next, end) in [
        (MODE, &["4 ok, 3 refused, 5 ok"][..], ["4 ok", "5 quota"]),
        (MODE, &["3 refused, 5 ok"], ["4 lost", "5 quota"]),
        (PROMPT, &["4 ok, 3 refused"], ["5 quota", "4 ok"]),
        (MODE, &["4 ok", "3 refused"], ["4 ok", "5 refused"]),
        (
            MODE,
            &["4 ok", "5 refused, 3 refused"],
            ["4 ok", "5 refused"],
        ),
        (MODE, &["4 ok, 5 ok, 3 refused"], ["4 ok", "5 ok"]),
        (MODE, &["5 ok, 3 refused"], ["5 ok", "4 lost"]),
        (MODE, &["5 refused, 3 refused"], ["5 refused", "4 lost"]),
    ] {
        check_replies(method, &[next], end, 1);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_limit_answers_no_acp_setup_once_an_account_took_it() {
    let all = "1 ok, 3 ok, 4 ok, 5 ok";
    // No later account gets the prompt.
    let prompt = &["1 ok, 3 ok, 4 ok", "5 ok"];
    check_replies(PROMPT, &[prompt], ["5 quota", "4 ok"], 0);
    check_replies(MODE, &[&[all]], ["4 ok", "5 ok"], 0);
    let model_last = &["5 ok, 4 ok, 1 ok, 3 ok"];
    check_replies(MODE, &[model_last], ["5 ok", "4 ok"], 0);
}

#[cfg(target_os = "linux")]
#[test]
fn a_limit_answers_an_acp_request_only_if_neither_later_account_did() {
    let all = "1 ok, 3 ok, 4 ok, 5 ok";
    for (next, last, end, code) in [
        ("5 quota", "3 refused", ["4 lost", "5 quota"], 1),
        ("4 ok, 5 quota", "5 ok, 3 refused", ["4 ok", "5 ok"], 1),
        ("4 ok, 5 ok, 3 quota", "3 refused", ["4 ok", "5 ok"], 1),
        ("4 ok, 5 ok, 3 quota", all, ["4 ok", "5 ok"], 0),
    ] {
        check_replies(MODE, &[&[next], &[last]], end, code);
    }
}

/// One `agy acp` run in which both accounts are `scripted`.
#[cfg(target_os = "linux")]
struct Moved<'a> {
    /// The host's requests, under the ids 1, 2 and so on. It waits for a reply to the one before a method with `then`.
    host: &'a [&'a str],
    acct_a: &'a [&'a str],
    acct_b: &'a [&'a str],
    /// The reply to each request, in the order they come.
    replies: &'a [&'a str],
    /// The requests each account did the work of.
    acts: [&'a [u8]; 2],
    /// The methods `acctB` gets.
    b_gets: &'a [&'a str],
    /// The account of the session afterwards: `acctB` once it has answered a prompt. Empty without a session.
    owner: &'a str,
    code: i32,
    /// What stderr says. Nothing when empty.
    says: &'a [&'a str],
}

#[cfg(target_os = "linux")]
impl Moved<'_> {
    fn check(&self) {
        let sandbox = sandbox("agy-acp-moved");
        script(&sandbox, "acctA", self.acct_a);
        script(&sandbox, "acctB", self.acct_b);
        let (mut host, _) = acp_with_stderr(&sandbox);
        for (before, method) in self.host.iter().enumerate() {
            let method = match method.strip_prefix("then ") {
                Some(method) => {
                    host.read_until("the reply before", |line| id_of(line) == before);
                    method
                }
                None => method,
            };
            let session = if method == NEW {
                String::new()
            } else {
                format!(r#""sessionId":"{CONVERSATION}""#)
            };
            host.send(&format!(
                r#"{{"jsonrpc":"2.0","id":{},"method":"{method}","params":{{{session}}}}}"#,
                before + 1
            ));
        }
        let (lines, status) = host.finish();

        let stderr = sandbox.fake_note("stderr");
        let case = format!(
            "{:?} {:?} {:?} {lines:#?} {stderr}",
            self.host, self.acct_a, self.acct_b
        );
        let acts = ["acctA.acts", "acctB.acts"].map(|file| sandbox.fake_note(file));
        assert_eq!(
            acts,
            self.acts
                .map(|ids| ids.iter().map(|id| format!("{id}\n")).collect::<String>()),
            "{case}"
        );
        let got = replies(&lines);
        let got: Vec<_> = got.iter().map(|(id, how)| format!("{id} {how}")).collect();
        assert_eq!(got, self.replies, "{case}");
        let b_stdin = sandbox.fake_note("acctB.stdin");
        let method = |line| {
            let line = serde_json::from_str::<serde_json::Value>(line).expect("json");
            line["method"].as_str().unwrap_or_default().to_owned()
        };
        assert_eq!(
            b_stdin.lines().map(method).collect::<Vec<_>>(),
            self.b_gets,
            "{case}"
        );
        assert_eq!(
            owner(&sandbox, CONVERSATION).unwrap_or_default(),
            self.owner,
            "{case}"
        );
        assert_eq!(status.code(), Some(self.code), "{case}");
        for part in self.says {
            assert!(stderr.contains(part), "{part}: {case}");
        }
        assert_eq!(stderr.is_empty(), self.says.is_empty(), "{case}");
        assert!(!stderr.contains("send"), "{case}");
        assert!(!stderr.contains("acct"), "names an account: {case}");
    }
}

#[cfg(target_os = "linux")]
const SETUP: [&str; 3] = ["initialize", "session/resume", "session/set_model"];
#[cfg(target_os = "linux")]
const CHECK_OUTCOME: &str = "may have run, so check its outcome before you repeat it.";

/// Nothing here depends on time. A CLI does one line after the other, and the host waits where a line must not overtake a
/// move.
#[cfg(target_os = "linux")]
#[test]
fn a_session_leaves_an_account_that_is_out_once_no_other_acp_request_can_be_at_work_there() {
    // The limit names the change of mode, so it tells nothing of the prompt. The prompt may be done already, with its reply
    // right behind, on its way or never there.
    for (shown, last, end) in [
        ("4 acts", "5 quota, 4 ended", "4 ok"),
        ("4 acts unseen", "5 quota, 4 ended", "4 ok"),
        ("4 acts", "5 quota", "4 lost"),
        ("4 acts unseen", "5 quota", "4 lost"),
        ("", "4 acts unseen, 5 quota, 4 ended", "4 ok"),
    ] {
        let moves = end == "4 ok";
        Moved {
            host: &[
                "initialize",
                "session/load",
                "session/set_model",
                PROMPT,
                MODE,
            ],
            acct_a: &["1 ok", "2 ok", "3 ok", shown, last],
            acct_b: &["1 ok", "2 ok", "3 ok", "4 ok", "5 acts unseen, 5 ended"],
            replies: &["1 ok", "2 ok", "3 ok", "5 quota", end],
            acts: [&[4], &[]],
            b_gets: if moves { &SETUP } else { &[] },
            owner: "acctA",
            code: 0,
            says: &[],
        }
        .check();
    }
    // The prompt ends only with a later request. Then the next prompt is on the other account.
    Moved {
        host: &[
            "initialize",
            "session/load",
            PROMPT,
            MODE,
            "then session/list",
            "then session/prompt",
        ],
        acct_a: &["1 ok", "2 ok", "3 acts unseen", "4 quota", "3 ended, 5 ok"],
        acct_b: &["1 ok", "2 ok", "3 acts, 3 ended"],
        replies: &["1 ok", "2 ok", "4 quota", "3 ok", "5 ok", "6 ok"],
        acts: [&[3], &[6]],
        b_gets: &["initialize", "session/resume", PROMPT],
        owner: "acctB",
        code: 0,
        says: &[],
    }
    .check();
    // The limit names one prompt while the other still runs.
    Moved {
        host: &["initialize", "session/load", PROMPT, PROMPT],
        acct_a: &["1 ok", "2 ok", "3 acts unseen", "4 quota, 3 ended"],
        acct_b: &["1 ok", "2 ok", "3 acts unseen, 3 ended"],
        replies: &["1 ok", "2 ok", "4 quota", "3 ok"],
        acts: [&[3], &[]],
        b_gets: &["initialize", "session/resume"],
        owner: "acctA",
        code: 0,
        says: &[CHECK_OUTCOME],
    }
    .check();
    // The CLI makes a new session, which then is the one that moves.
    Moved {
        host: &["initialize", "session/load", NEW, MODE],
        acct_a: &["1 ok", "2 ok", "3 acts unseen", "4 quota, 3 opened"],
        acct_b: &["1 ok", "2 ok", "3 acts unseen, 3 opened"],
        replies: &["1 ok", "2 ok", "4 quota", "3 ok"],
        acts: [&[3], &[]],
        b_gets: &["initialize", "session/resume"],
        owner: "acctA",
        code: 0,
        says: &[],
    }
    .check();
}

#[cfg(target_os = "linux")]
#[test]
fn work_that_ends_with_a_limit_runs_nowhere_else_and_the_next_acp_prompt_runs_on_the_next_account()
{
    // The first two write the same bytes, and only the second did the work.
    for (limit, did) in [
        ("4 quota", &[][..]),
        ("4 acts unseen, 4 quota", &[4]),
        ("4 acts, 4 quota", &[4]),
    ] {
        for method in [PROMPT, NEW, "session/fork"] {
            for (next, end, owner) in [
                ("4 acts, 4 ended", "5 ok", "acctB"),
                // The next account stops without a word.
                ("4 acts unseen, 4 exits", "5 lost", "acctA"),
            ] {
                Moved {
                    host: &[
                        "initialize",
                        "session/load",
                        "session/set_model",
                        method,
                        "then session/prompt",
                    ],
                    acct_a: &["1 ok", "2 ok", "3 ok", limit, "5 quota"],
                    acct_b: &["1 ok", "2 ok", "3 ok", next],
                    replies: &["1 ok", "2 ok", "3 ok", "4 quota", end],
                    acts: [did, &[5]],
                    b_gets: &[&SETUP[..], &[PROMPT]].concat(),
                    owner,
                    code: 0,
                    says: &[
                        "no other account runs the work that hit the limit",
                        CHECK_OUTCOME,
                    ],
                }
                .check();
            }
        }
    }
}

/// `acctA` hits its limit in the last request. `acctB` gets the setup and refuses the model.
#[cfg(target_os = "linux")]
#[test]
fn a_failed_move_tells_what_ran_and_never_asks_for_a_retry() {
    let all_answered = "Every request has its answer.";
    let none_ran = "No open request ran.";
    // Everything counts from the request 4 on, and for `acctB` from its line 3 on.
    for (last, acct_a, acct_b, ends, acts, says) in [
        (
            &[PROMPT, MODE][..],
            &["4 acts, 4 ended", "5 quota"][..],
            &["", "4 ok, 3 refused"][..],
            &["4 ok", "5 ok"][..],
            &[4][..],
            all_answered,
        ),
        (
            &[PROMPT, MODE],
            &["4 acts, 4 ended", "5 quota"],
            &["", "3 refused"],
            &["4 ok", "5 quota"],
            &[4],
            none_ran,
        ),
        (
            &[NEW],
            &["4 acts unseen, 4 quota"],
            &["3 refused"],
            &["4 quota"],
            &[4],
            CHECK_OUTCOME,
        ),
        (
            &[PROMPT],
            &["4 quota"],
            &["3 refused"],
            &["4 quota"],
            &[],
            CHECK_OUTCOME,
        ),
        (
            &["session/list"],
            &["4 quota"],
            &["3 refused"],
            &["4 quota"],
            &[],
            all_answered,
        ),
    ] {
        let setup = ["1 ok", "2 ok", "3 ok"];
        // Only the change of mode is part of the setup.
        let open = if last.contains(&MODE) {
            &[MODE][..]
        } else {
            &[]
        };
        Moved {
            host: &[&["initialize", "session/load", "session/set_model"], last].concat(),
            acct_a: &[&setup, acct_a].concat(),
            acct_b: &[&setup[..2], acct_b].concat(),
            replies: &[&setup, ends].concat(),
            acts: [acts, &[]],
            b_gets: &[&SETUP, open].concat(),
            owner: "acctA",
            code: 1,
            says: &["refused session/set_model before it resumed session", says],
        }
        .check();
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_limit_before_the_first_acp_session_moves_nothing_and_says_what_may_have_run() {
    for (method, limit, acts, says) in [
        ("authenticate", "2 quota", &[][..], "No open request ran."),
        (NEW, "2 acts unseen, 2 quota", &[2], CHECK_OUTCOME),
    ] {
        Moved {
            host: &["initialize", method],
            acct_a: &["1 ok", limit],
            acct_b: &[],
            replies: &["1 ok", "2 quota"],
            acts: [acts, &[]],
            b_gets: &[],
            owner: "",
            code: 0,
            says: &["before antigravity named a valid session id", says],
        }
        .check();
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_finished_acp_request_keeps_its_answer_when_the_session_moves() {
    Moved {
        host: &["initialize", "session/load", "session/list", MODE],
        acct_a: &["1 ok", "2 ok", "3 acts unseen", "4 quota, 3 ok"],
        acct_b: &["1 ok", "2 ok", "3 ok"],
        replies: &["1 ok", "2 ok", "3 ok", "4 ok"],
        acts: [&[3], &[]],
        b_gets: &["initialize", "session/resume", MODE],
        owner: "acctA",
        code: 0,
        says: &[],
    }
    .check();
}

/// The host sends the prompt while `acctB` still sets up, as its question shows.
#[cfg(target_os = "linux")]
#[test]
fn an_acp_request_that_no_account_got_ends_with_an_error_that_says_so() {
    let sandbox = sandbox("agy-acp-unsent");
    script(&sandbox, "acctA", &["1 ok", "2 ok", "", "4 quota"]);
    script(&sandbox, "acctB", &["1 ok", "", "3 asks 43", "2 refused"]);
    let mut command = sandbox.wrapper(&[]);
    command.args(["agy", "acp"]);
    let mut host = Host::start(command);
    for (id, method) in [
        (1, "session/load"),
        (2, "session/set_model"),
        (3, "authenticate"),
        (4, "session/list"),
    ] {
        host.send(&about_the_session(&format!(
            r#""id":{id},"method":"{method}""#
        )));
    }
    host.read_until("the question", |line| id_of(line) == 43);
    host.send(&prompt("5"));
    host.send(ACCEPT);
    let (lines, status) = host.finish();
    assert_eq!(status.code(), Some(1), "{lines:#?}");
    let expected = [
        (1, "ok"),
        (2, "ok"),
        (4, "quota"),
        (43, "ok"),
        (3, "lost"),
        (5, "unsent"),
    ];
    assert_eq!(replies(&lines), expected.map(|(id, how)| (id.into(), how)));
}

/// `acctA` opens `CONVERSATION` and then `LATER`, and hits its limit in a prompt for the first. `acctB` takes over as
/// `next` says and shows `script` instead of an answer to the next prompt, if there is one. Checks the `reply` to that prompt
/// `id` and whose the sessions are. `LATER` always belongs to `acctB`, the first account to open it.
#[cfg(target_os = "linux")]
fn check_owner_after_a_move(
    case: &str,
    (next, script): (&str, Option<&str>),
    (id, reply): (u8, &str),
    earlier: &str,
) {
    let sandbox = sandbox("agy-acp-earlier");
    sandbox.set_behavior("acctA", "limited");
    sandbox.set_behavior("acctB", next);
    if let Some(line) = script {
        sandbox.set_script("acctB", &[line.to_owned()]);
    }
    let mut host = open_two_sessions(&sandbox);
    // `closing` stops with a part of a prompt that fits in no pipe, so that prompt did not run.
    let size = if next == "closing" { 1 << 20 } else { 8 };
    let content = format!(r#"[{{"type":"text","text":"{}"}}]"#, "x".repeat(size));
    host.send(&prompt("0"));
    host.read_until("the limit", |line| id_of(line) == 0);
    host.send(&prompt(&id.to_string()).replace("[]", &content));
    host.read_until("the prompt's answer", |line| id_of(line) == id);
    let (lines, _) = host.finish();

    let mut answers = replies(&lines);
    answers.retain(|(id, _)| id != "cli");
    let expected = [
        (1.into(), "ok"),
        (0.into(), "quota"),
        ("open".into(), "ok"),
        (id.into(), reply),
    ];
    assert_eq!(answers, expected, "{case}");
    check_owners(&sandbox, case, earlier);
}

#[cfg(target_os = "linux")]
fn open_two_sessions(sandbox: &Sandbox) -> Host {
    let mut command = sandbox.wrapper(&[]);
    command.args(["agy", "acp"]);
    let mut host = Host::start(command);
    for (id, session) in [("1", CONVERSATION), ("\"open\"", LATER)] {
        host.send(&format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"session/load","params":{{"sessionId":"{session}","cwd":"/w","mcpServers":[]}}}}"#
        ));
    }
    host.read_until("the first session", |line| id_of(line) == 1);
    host
}

/// Checks the account each session is saved for and the one a new start of it runs on.
#[cfg(target_os = "linux")]
fn check_owners(sandbox: &Sandbox, case: &str, earlier: &str) {
    // Both accounts have usage again, so a new start goes where its session belongs.
    sandbox.set_behavior("acctA", "ok");
    sandbox.seed("acctA", &[], Some(1));
    for (session, account) in [(CONVERSATION, earlier), (LATER, "acctB")] {
        assert_eq!(owner(sandbox, session).as_deref(), Some(account), "{case}");
        let start = ["agy", "-p", "hi", "--output-format", "json"];
        let again = run(
            sandbox,
            &[&start[..], &["--conversation", session]].concat(),
        );
        let ran = format!("ok from {account}");
        assert!(text(&again.stdout).contains(&ran), "{case}: {again:?}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn an_earlier_acp_session_changes_its_account_only_with_an_answer_to_its_prompt() {
    let update = |update: &str| {
        format!(
            r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"{CONVERSATION}","update":{{{update}"content":{{"type":"text","text":"MCP server unavailable."}}}}}}}}"#
        )
    };
    // The protocol lets an agent say this at any time, so it is the same line whether or not the CLI read the prompt.
    let warning = update(r#""sessionUpdate":"agent_message_chunk","#);
    let asking = format!(
        r#"{{"jsonrpc":"2.0","id":"cli","method":"session/request_permission","params":{{"sessionId":"{CONVERSATION}","toolCall":{{"toolCallId":"t"}},"options":[]}}}}"#
    );
    let cancelled = r#"{"jsonrpc":"2.0","id":2,"result":{"stopReason":"cancelled"}}"#.to_owned();
    for (case, next, script, reply, earlier) in [
        ("an answer", "ok", None, "ok", "acctB"),
        (
            "a warning, unread",
            "leaving",
            Some(&warning),
            "lost",
            "acctA",
        ),
        ("a warning, read", "ok", Some(&warning), "lost", "acctA"),
        (
            "a warning, half read",
            "closing",
            Some(&warning),
            "unsent",
            "acctA",
        ),
        ("cancelled", "ok", Some(&cancelled), "ok", "acctA"),
        ("no kind", "leaving", Some(&update("")), "lost", "acctA"),
        ("a question", "ok", Some(&asking), "lost", "acctA"),
    ] {
        let next = (next, script.map(String::as_str));
        check_owner_after_a_move(case, next, (2, reply), earlier);
    }
}

/// A start of the session while its own account is out. `acctB` opens it either way.
#[cfg(target_os = "linux")]
#[test]
fn an_acp_session_that_only_opens_on_another_account_stays_at_home() {
    let lost_later = ["1 ok", "2 Authentication required"];
    let (cancelled, ended) = (["1 ok", "2 cancelled"], ["1 ok", "2 ended"]);
    for (case, prompts, script, home) in [
        ("no prompt", false, None, "acctA"),
        ("signed out from the start", true, None, "acctA"),
        ("signed out later", true, Some(&lost_later), "acctA"),
        ("cancelled", true, Some(&cancelled), "acctA"),
        ("ended", true, Some(&ended), "acctB"),
        ("an answer", true, None, "acctB"),
    ] {
        let sandbox = sandbox("agy-acp-away");
        let start = ["agy", "-p", "hi", "--output-format", "json"];
        let again = |expected: &str| {
            let output = run(
                &sandbox,
                &[&start[..], &["--conversation", CONVERSATION]].concat(),
            );
            let ran = format!("ok from {expected}");
            assert!(text(&output.stdout).contains(&ran), "{case}: {output:?}");
            assert_eq!(owner(&sandbox, CONVERSATION).as_deref(), Some(expected));
        };
        again("acctA");
        sandbox.seed("acctA", &[], Some(FAR_RESET));
        if let Some(lines) = script {
            self::script(&sandbox, "acctB", lines);
        }
        if case == "signed out from the start" {
            sandbox.set_behavior("acctB", "signed-out");
        }
        let mut command = sandbox.wrapper(&[]);
        command.args(["agy", "acp"]);
        let mut host = Host::start(command);
        host.send(&format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"session/load","params":{{"sessionId":"{CONVERSATION}","cwd":"/w","mcpServers":[]}}}}"#
        ));
        host.read_until("the load's answer", |line| id_of(line) == 1);
        if prompts {
            host.send(&prompt("2"));
            host.read_until("the prompt's answer", |line| id_of(line) == 2);
        }
        host.finish();
        assert_eq!(
            owner(&sandbox, CONVERSATION).as_deref(),
            Some(home),
            "{case}"
        );
        sandbox.seed("acctA", &[], Some(1));
        sandbox.set_behavior("acctB", "ok");
        again(home);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn an_answer_to_another_request_moves_no_acp_session_and_answers_no_prompt() {
    // The host can use the id of an answered request again, here for the prompt. The repeat is dropped. The new CLI has the
    // prompt in its pipe when it stops without a word on it, so the prompt may have run there.
    let repeat = Some(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#);
    check_owner_after_a_move("a repeat", ("leaving", repeat), (1, "lost"), "acctA");
    let stray =
        format!(r#"{{"jsonrpc":"2.0","id":"cli","result":{{"sessionId":"{CONVERSATION}"}}}}"#);
    let next = ("leaving", Some(stray.as_str()));
    check_owner_after_a_move("a stray answer", next, (2, "lost"), "acctA");
}

#[cfg(target_os = "linux")]
#[test]
fn an_old_answer_is_not_the_answer_to_a_later_acp_prompt_with_the_same_id() {
    // `acctB` answers a prompt for `LATER`. The host then uses the id again for `CONVERSATION`, and `acctB` answers that
    // prompt or only repeats its old answer. The host sees the same two lines either way.
    let ended = r#"{"jsonrpc":"2.0","id":2,"result":{"stopReason":"end_turn"}}"#;
    let refused =
        r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32601,"message":"Method not found"}}"#;
    for (case, script, expected, earlier) in [
        ("an answer", None, ["ok", "ok"], "acctB"),
        ("an old answer", Some(ended), ["ok", "lost"], "acctA"),
        (
            "an old refusal",
            Some(refused),
            ["refused", "lost"],
            "acctA",
        ),
    ] {
        let sandbox = sandbox("agy-acp-id-again");
        sandbox.set_behavior("acctA", "limited");
        if let Some(line) = script {
            sandbox.set_behavior("acctB", "repeating");
            sandbox.set_script("acctB", &[line.to_owned()]);
        }
        let mut host = open_two_sessions(&sandbox);
        host.send(&prompt("0"));
        host.read_until("the limit", |line| id_of(line) == 0);
        host.send(&prompt("2").replace(CONVERSATION, LATER));
        host.read_until("the first answer", |line| id_of(line) == 2);
        host.send(&prompt("2"));
        host.read_until("the second answer", |line| id_of(line) == 2);
        let (lines, _) = host.finish();

        let answers = replies(&lines).into_iter().filter(|(id, _)| id == 2);
        let answers: Vec<_> = answers.map(|(_, reply)| reply).collect();
        assert_eq!(answers, expected, "{case}");
        check_owners(&sandbox, case, earlier);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_cancellation_names_only_the_latest_acp_request_with_its_id() {
    let sandbox = sandbox("agy-acp-cancel");
    sandbox.set_behavior("acctA", "stuck");
    let mut command = sandbox.wrapper(&[]);
    command.args(["agy", "acp"]);
    let mut host = Host::start(command);
    let list = r#"{"jsonrpc":"2.0","id":"list","method":"session/list","params":{}}"#;
    host.send(list);
    host.send(list);
    host.send(r#"{"jsonrpc":"2.0","method":"$/cancel_request","params":{"requestId":"list"}}"#);
    host.finish();

    let got = sandbox.fake_note("acctA.stdin");
    let got: Vec<serde_json::Value> = got
        .lines()
        .map(|line| serde_json::from_str(line).expect("json"))
        .collect();
    let cancelled = &got[2]["params"]["requestId"];
    assert_eq!(
        [&got[0]["id"], &got[1]["id"]].map(|id| id == cancelled),
        [false, true],
        "{got:?}"
    );
}

#[cfg(target_os = "linux")]
const ACCEPT: &str = r#"{"jsonrpc":"2.0","id":43,"result":{"action":"accept"}}"#;

/// Sends each request in `requests`, an id and a method. Then answers the form that the CLI shows for `asking` with
/// `end`, and checks that the form names the host's own id for the request it is about.
#[cfg(target_os = "linux")]
fn check_form(sandbox: &Sandbox, requests: &[(&str, &str)], about: &str, end: &str) -> Vec<String> {
    let mut command = sandbox.wrapper(&[]);
    command.args(["agy", "acp"]);
    let mut host = Host::start(command);
    for (id, method) in requests {
        host.send(&format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{{"sessionId":"{CONVERSATION}"}}}}"#
        ));
    }
    host.read_until("the form", |line| id_of(line) == 43);
    host.send(end);
    let (lines, _) = host.finish();
    let form = lines.iter().find(|line| id_of(line) == 43).expect("form");
    let form: serde_json::Value = serde_json::from_str(form).expect("json");
    let about: serde_json::Value = serde_json::from_str(about).expect("json");
    let params = serde_json::json!({"requestId": about, "message": "Which workspace?"});
    assert_eq!(form["params"], params);
    lines
}

#[cfg(target_os = "linux")]
fn cancel(id: &str) -> String {
    format!(r#"{{"jsonrpc":"2.0","method":"$/cancel_request","params":{{"requestId":{id}}}}}"#)
}

#[cfg(target_os = "linux")]
#[test]
fn a_form_about_an_acp_request_with_a_used_id_names_the_id_the_host_gave_it() {
    for id in ["9", "\"r\""] {
        for (end, reply) in [(ACCEPT, "ok"), (&cancel(id), "refused")] {
            let sandbox = sandbox("agy-acp-form");
            sandbox.set_behavior("acctA", "asking");
            let requests = [(id, "initialize"), (id, "authenticate")];
            let lines = check_form(&sandbox, &requests, id, end);
            let id: serde_json::Value = serde_json::from_str(id).expect("json");
            let expected = [(id.clone(), "ok"), (43.into(), "ok"), (id, reply)];
            assert_eq!(replies(&lines), expected);
        }
    }
}

#[cfg(target_os = "linux")]
fn asking_after_a_limit() -> Sandbox {
    let sandbox = sandbox("agy-acp-form-again");
    sandbox.set_behavior("acctA", "limited");
    sandbox.set_behavior("acctB", "asking");
    sandbox
}

#[cfg(target_os = "linux")]
#[test]
fn the_next_account_can_ask_about_an_acp_request_that_is_still_open() {
    let requests = [
        ("1", "session/load"),
        ("\"open\"", "authenticate"),
        ("2", "session/prompt"),
    ];
    for (end, reply) in [(ACCEPT, "ok"), (&cancel("\"open\""), "refused")] {
        let lines = check_form(&asking_after_a_limit(), &requests, "\"open\"", end);
        let expected = [
            (1.into(), "ok"),
            (2.into(), "quota"),
            (43.into(), "ok"),
            ("open".into(), reply),
        ];
        assert_eq!(replies(&lines), expected);
    }
}

/// The host waits for no such request, and may have used its id for the prompt.
#[cfg(target_os = "linux")]
#[test]
fn a_form_about_an_acp_request_that_has_its_answer_never_reaches_the_host() {
    for ids in [
        ["6", "7", "8", "9"],
        ["6", "7", "8", "8"],
        ["1", "1", "1", "2"],
        ["1", "1", "1", "1"],
        ["\"r\"", "\"r\"", "\"r\"", "\"r\""],
    ] {
        let sandbox = asking_after_a_limit();
        let mut command = sandbox.wrapper(&[]);
        command.args(["agy", "acp"]);
        let mut host = Host::start(command);
        let methods = [
            "initialize",
            "session/load",
            "authenticate",
            "session/prompt",
        ];
        for (id, method) in ids.into_iter().zip(methods) {
            host.send(&format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{{"sessionId":"{CONVERSATION}"}}}}"#
            ));
        }
        let (lines, status) = host.finish();

        let id = |at: usize| serde_json::from_str::<serde_json::Value>(ids[at]).expect("json");
        let expected = [
            (id(0), "ok"),
            (id(1), "ok"),
            (id(2), "ok"),
            (id(3), "quota"),
        ];
        assert_eq!(replies(&lines), expected);
        assert_eq!(status.code(), Some(1));
        let b_stdin = sandbox.fake_note("acctB.stdin");
        let dismissal = r#"{"jsonrpc":"2.0","id":43,"result":{"action":"cancel"}}"#;
        assert!(b_stdin.contains(dismissal), "{b_stdin}");
        assert!(!b_stdin.contains("session/prompt"), "{b_stdin}");
    }
}

/// `acctA` asks the host about a sign-in under the id `old` and hits its limit. `acctB` gets the sign-in again and asks
/// under `new`. The next line ends both question and sign-in there. Returns the host with both questions open, and their
/// ids there.
#[cfg(target_os = "linux")]
fn two_questions(sandbox: &Sandbox, old: &str, new: &str) -> (Host, [String; 2]) {
    let asks = |id: &str| format!("2 asks {id}");
    script(sandbox, "acctA", &["1 ok", &asks(old), "3 quota"]);
    let end = format!("2 withdraws {new}, 2 ok");
    script(sandbox, "acctB", &["1 ok", &asks(new), &end]);
    let mut command = sandbox.wrapper(&[]);
    command.args(["agy", "acp"]);
    let mut host = Host::start(command);
    for (id, method) in [
        (1, "session/load"),
        (2, "authenticate"),
        (3, "session/list"),
    ] {
        host.send(&about_the_session(&format!(
            r#""id":{id},"method":"{method}""#
        )));
    }
    let question = |host: &mut Host| {
        host.read_until("a question", |line| line.contains("elicitation/create"));
        id_of(host.seen.last().expect("question")).to_string()
    };
    let first = question(&mut host);
    let second = question(&mut host);
    (host, [first, second])
}

#[cfg(target_os = "linux")]
#[test]
fn an_answer_to_a_question_of_the_old_account_never_reaches_the_next_one() {
    let answer = |id: &str, choice: &str| {
        format!(
            r#"{{"jsonrpc":"2.0","id":{id},"result":{{"action":"accept","content":{{"choice":"{choice}"}}}}}}"#
        )
    };
    for (old, new) in [
        ("43", "44"),
        ("43", "43"),
        ("\"q\"", "\"q\""),
        ("\"q\"", "\"s\""),
    ] {
        for old_first in [true, false] {
            let sandbox = sandbox("agy-acp-late-answer");
            let (mut host, [first, second]) = two_questions(&sandbox, old, new);
            let mut answers = [answer(&first, "allow"), answer(&second, "reject")];
            if !old_first {
                answers.reverse();
            }
            for answer in &answers {
                host.send(answer);
            }
            let (lines, status) = host.finish();

            assert!(status.success(), "{lines:#?}");
            let ends = replies(&lines);
            let ends = ends.iter().filter(|(id, _)| *id == 2);
            assert_eq!(ends.collect::<Vec<_>>(), [&(2.into(), "ok")], "{lines:#?}");
            let b_stdin = sandbox.fake_note("acctB.stdin");
            let got: Vec<_> = b_stdin
                .lines()
                .filter(|line| line.contains("accept"))
                .collect();
            assert_eq!(got, [answer(new, "reject")]);
            assert_ne!(first, second);
            assert!(lines.contains(&cancel(&first)), "{lines:#?}");
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_cancelled_acp_question_has_the_id_the_host_knows() {
    let sandbox = sandbox("agy-acp-cancelled-question");
    let (mut host, [_, second]) = two_questions(&sandbox, "43", "43");
    host.send(&cancel("2"));
    let (lines, _) = host.finish();
    assert!(lines.contains(&cancel(&second)), "{lines:#?}");
}

#[cfg(target_os = "linux")]
fn about_the_session(head: &str) -> String {
    format!(r#"{{"jsonrpc":"2.0",{head},"params":{{"sessionId":"{CONVERSATION}"}}}}"#)
}

/// How each prompt that was not refused ended.
#[cfg(target_os = "linux")]
fn stop_reasons(lines: &[String]) -> Vec<(serde_json::Value, String)> {
    let ends = lines.iter().filter(|line| line.contains("stopReason"));
    let ends = ends.map(|line| serde_json::from_str::<serde_json::Value>(line).expect("json"));
    ends.map(|end| {
        let reason = end["result"]["stopReason"].as_str().expect("a stop reason");
        (end["id"].clone(), reason.to_owned())
    })
    .collect()
}

/// Nothing here depends on time. The limit of `acctA` proves that it has the cancellation, and the form that `acctB`
/// shows proves that it still sets up when the host cancels.
#[cfg(target_os = "linux")]
#[test]
fn a_prompt_the_host_cancelled_never_runs_on_the_next_account() {
    let list = r#"{"jsonrpc":"2.0","id":"list","method":"session/list","params":{}}"#;
    for the_limit in ["ends another request", "ends the prompt", "comes first"] {
        for id in ["1", "\"p\""] {
            for stop in [
                cancel(id),
                about_the_session(r#""method":"session/cancel""#),
                about_the_session(r#""id":"close","method":"session/close""#),
            ] {
                // The host cancels the prompt while it waits for the next account.
                let comes_first = the_limit == "comes first";
                let sandbox = if comes_first {
                    asking_after_a_limit()
                } else {
                    let sandbox = sandbox("agy-acp-cancelled-prompt");
                    sandbox.set_behavior("acctA", "deaf");
                    sandbox
                };
                let mut command = sandbox.wrapper(&[]);
                command.args(["agy", "acp"]);
                let mut host = Host::start(command);
                // The prompt uses this id again, so the CLIs know it under another one.
                let load = format!(r#""id":{id},"method":"session/load""#);
                host.send(&about_the_session(&load));
                if comes_first {
                    host.send(&about_the_session(r#""id":"open","method":"authenticate""#));
                    host.send(&prompt("\"first\""));
                    host.read_until("the form", |line| id_of(line) == 43);
                }
                host.send(&prompt(id));
                if the_limit == "ends another request" {
                    host.send(list);
                }
                host.send(&stop);
                if comes_first {
                    host.send(ACCEPT);
                }
                host.read_until("the end of the prompt", |line| line.contains("stopReason"));
                host.send(&prompt(id));
                let (lines, status) = host.finish();

                let case = format!("the limit {the_limit}, {stop}: {lines:#?}");
                assert!(status.success(), "{case}");
                let id: serde_json::Value = serde_json::from_str(id).expect("json");
                let ends = ["cancelled", "end_turn"].map(|reason| (id.clone(), reason.to_owned()));
                assert_eq!(stop_reasons(&lines), ends, "{case}");
                let closed = lines.iter().filter(|line| id_of(line) == "close");
                assert_eq!(
                    closed.count(),
                    usize::from(stop.contains("close")),
                    "{case}"
                );
                let b_stdin = sandbox.fake_note("acctB.stdin");
                assert_eq!(b_stdin.matches("session/prompt").count(), 1, "{b_stdin}");
                assert!(!b_stdin.contains("cancel"), "{b_stdin}");
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_cancellation_ends_only_its_own_acp_prompt() {
    for (cancelled, other, limit) in [("2", "4", "3 quota"), ("4", "2", "2 quota")] {
        let sandbox = sandbox("agy-acp-other-prompt");
        script(&sandbox, "acctA", &["1 ok", "", "", limit]);
        script(&sandbox, "acctB", &["1 ok", "2 ended"]);
        let id = |id: &str| serde_json::from_str::<serde_json::Value>(id).expect("json");
        let mut command = sandbox.wrapper(&[]);
        command.args(["agy", "acp"]);
        let mut host = Host::start(command);
        host.send(&about_the_session(r#""id":1,"method":"session/load""#));
        host.send(&prompt("2"));
        host.send(&prompt("4"));
        host.send(&cancel(cancelled));
        host.read_until("the limit", |line| id_of(line) == id(other));
        host.send(&prompt("5"));
        let (lines, status) = host.finish();

        assert!(status.success(), "{lines:#?}");
        let ends = [
            (id(cancelled), "cancelled".to_owned()),
            (id("5"), "end_turn".to_owned()),
        ];
        assert_eq!(stop_reasons(&lines), ends, "{lines:#?}");
        let mut limits = replies(&lines);
        limits.retain(|(_, how)| *how == "quota");
        assert_eq!(limits, [(id(other), "quota")], "{lines:#?}");
        let b_stdin = sandbox.fake_note("acctB.stdin");
        let prompts = b_stdin
            .lines()
            .filter(|line| line.contains("session/prompt"));
        assert_eq!(prompts.map(id_of).collect::<Vec<_>>(), [id("5")]);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn an_acp_prompt_with_an_empty_session_id_does_not_stop_the_wrapper() {
    let sandbox = sandbox("agy-acp-empty-id");
    let mut command = sandbox.wrapper(&[]);
    command.args(["agy", "acp"]);
    let mut host = Host::start(command);
    host.send(&prompt("1").replace(CONVERSATION, ""));
    host.send(&prompt("2"));
    let (lines, status) = host.finish();
    assert_eq!(replies(&lines), [(1.into(), "ok"), (2.into(), "ok")]);
    assert!(status.success(), "{status}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_prompt_a_limit_already_answered_is_not_sent_again_on_a_later_switch() {
    let sandbox = sandbox("agy-acp-answered");
    sandbox.set_behavior("acctA", "limited");
    sandbox.seed("acctB", &[], Some(FAR_RESET));
    let mut command = sandbox.wrapper(&[]);
    command.args(["agy", "acp"]);
    let mut host = Host::start(command);
    host.send(
        r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":"/w","mcpServers":[]}}"#,
    );
    host.send(&prompt("2"));
    host.read_until("the limit's answer", |line| id_of(line) == 2);
    sandbox.seed("acctB", &[], Some(1));
    for id in [3, 4] {
        host.send(&prompt(&id.to_string()));
        host.read_until("an answer", |line| id_of(line) == id);
    }
    let (lines, _) = host.finish();

    let mut answered: Vec<_> = lines.iter().map(|line| id_of(line)).collect();
    answered.retain(|id| !id.is_null());
    assert_eq!(answered, [1, 2, 3, 4], "{lines:#?}");
    let b_stdin = sandbox.fake_note("acctB.stdin");
    let prompts: Vec<_> = b_stdin.lines().filter(|l| l.contains("prompt")).collect();
    assert_eq!(prompts, [prompt("4")]);
    assert!(
        sandbox
            .decision_log()
            .contains("switch from=acctA to=acctB")
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_failed_usage_read_is_not_retried_on_every_status() {
    let sandbox = sandbox("agy-backoff");
    sandbox.set_behavior("acctA", "signed-out");
    assert_eq!(
        run(&sandbox, &["status", "antigravity"]).status.code(),
        Some(0)
    );
    assert!(sandbox.fake_note("acctA.args").contains("usage"));
    fs::remove_file(sandbox.fake_dir.join("acctA.args")).expect("clear note");
    run(&sandbox, &["status", "antigravity"]);
    assert!(sandbox.fake_note("acctA.args").is_empty());
}

#[cfg(not(target_os = "linux"))]
#[test]
fn outside_linux_a_second_antigravity_account_is_refused() {
    let sandbox = sandbox("agy-keychain");
    let output = run(&sandbox, &["antigravity", "-p", "hi"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output.stderr).contains("system keychain"));
}

#[test]
fn the_default_account_runs_agy_untouched_under_either_name() {
    let sandbox = Sandbox::for_cli("agy-default", "antigravity");
    sandbox.install_fake_as("agy");
    for name in ["antigravity", "agy"] {
        let output = run(&sandbox, &[name, "-p", "hi"]);
        assert!(
            text(&output.stdout).starts_with("acct=antigravity-cli\n"),
            "{}",
            text(&output.stderr)
        );
        assert_eq!(sandbox.fake_note("antigravity-cli.args"), "-p\nhi");
        assert_ne!(
            sandbox.fake_note("antigravity-cli.env"),
            "DBUS_SESSION_BUS_ADDRESS=disabled:"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn agy_usage_shows_the_pool_across_accounts_with_the_soonest_reset() {
    let sandbox = sandbox("agy-pooled");
    sandbox.seed(
        "acctB",
        &[
            ("five_hour", 0.9, FAR_RESET - 5 * 3600),
            ("seven_day", 0.5, FAR_WEEK + 86_400),
        ],
        None,
    );
    let output = run(&sandbox, &["agy", "usage", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));

    let expected = USAGE
        .trim_end()
        .replace(
            r#""window":"5h","remaining_fraction":0.58,"reset_time":"2100-01-01T00:00:00Z""#,
            r#""window":"5h","remaining_fraction":0.34,"reset_time":"2099-12-31T19:00:00Z""#,
        )
        .replace(
            r#""window":"weekly","remaining_fraction":0.39,"#,
            r#""window":"weekly","remaining_fraction":0.445,"#,
        );
    assert_eq!(text(&output.stdout), format!("{expected}\n"));
    assert!(sandbox.fake_note("acctA.args").contains("usage"));
}

#[cfg(target_os = "linux")]
#[test]
fn agy_usage_shows_nothing_left_when_no_account_can_take_work() {
    let sandbox = sandbox("agy-pool-full");
    sandbox.set_behavior("acctA", "spent");
    sandbox.seed(
        "acctB",
        &[
            ("five_hour", 0.0, FAR_RESET - 5 * 3600),
            ("seven_day", 1.0, FAR_WEEK + 86_400),
        ],
        None,
    );
    let output = run(&sandbox, &["agy", "usage", "--json"]);
    let expected = USAGE
        .trim_end()
        .replace(
            r#""window":"5h","remaining_fraction":0.58,"#,
            r#""window":"5h","remaining_fraction":0,"#,
        )
        .replace(
            r#""window":"weekly","remaining_fraction":0.39,"#,
            r#""window":"weekly","remaining_fraction":0.195,"#,
        );
    assert_eq!(text(&output.stdout), format!("{expected}\n"));
}
