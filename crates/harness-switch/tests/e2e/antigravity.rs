//! Antigravity (`agy`) picks its account at launch from usage `agy usage --json` reports, reruns a conversation on
//! the next account when one runs out of quota, and reaches a managed account's home only through the checked
//! `--app_data_dir` override.

use std::fs;
use std::process::{Output, Stdio};

use harness_switch::usage::{AccountId, UsageUpdate, Window};

use crate::sandbox::Sandbox;

const FAR_RESET: i64 = 4_102_444_800;
const FAR_WEEK: i64 = 4_103_049_600;
const USAGE: &str = include_str!("../fixtures/antigravity_usage.json");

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
        windows: [(
            "five_hour".to_owned(),
            Window {
                used: 0.99,
                resets_at: FAR_RESET,
            },
        )]
        .into(),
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

const CONVERSATION: &str = "5f4f5ae2-9519-40ca-add4-f76886ed463d";

#[cfg(target_os = "linux")]
#[test]
fn a_quota_error_reruns_the_conversation_on_the_next_account() {
    for format in ["stream-json", "json"] {
        let sandbox = sandbox(&format!("agy-switch-{format}"));
        sandbox.set_behavior("acctA", "limited");
        let output = run(&sandbox, &["agy", "-p", "hi", "--output-format", format]);
        assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
        let stdout = text(&output.stdout);
        assert!(stdout.contains("ok from acctB"), "{stdout}");
        assert!(!stdout.contains("exhausted your quota"), "{stdout}");

        assert_eq!(
            sandbox.fake_note("acctB.args").lines().collect::<Vec<_>>(),
            [
                "--app_data_dir=../../homes/acctB",
                "-p",
                "hi",
                "--output-format",
                format,
                "--conversation",
                CONVERSATION
            ]
        );
        let log = sandbox.decision_log();
        assert!(
            log.contains(&format!(
                "switch from=acctA to=acctB session={CONVERSATION}"
            )),
            "{log}"
        );
        let until = sandbox.usage_of("acctA").blocked_until;
        assert!(until.is_some_and(|until| until > harness_switch::clock::now()));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn with_every_account_out_the_run_stops_and_says_so_without_the_left_out_default() {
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
    let output = run(
        &sandbox,
        &["agy", "-p", "hi", "--output-format", "stream-json"],
    );
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        text(&output.stdout).matches("exhausted your quota").count(),
        1
    );
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains("no other antigravity account can take this session"),
        "{stderr}"
    );
    for name in ["acctA", "acctB"] {
        assert!(sandbox.fake_note(&format!("{name}.args")).contains("-p"));
    }
    assert!(sandbox.fake_note("antigravity-cli.args").is_empty());
    assert!(sandbox.decision_log().contains("no-account-left"));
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

#[test]
fn a_caller_that_names_its_own_agy_home_runs_untouched_with_no_pick() {
    let sandbox = Sandbox::for_cli("agy-caller-home", "antigravity");
    sandbox.install_fake_as("agy");
    let home = sandbox.home_of("acctA");
    fs::create_dir_all(&home).expect("home");
    let agy = sandbox
        .bin
        .join(format!("agy{}", std::env::consts::EXE_SUFFIX));
    sandbox.write_raw_config(&format!(
        "[antigravity]\nbinary = '{}'\nhomes = ['{}']\n",
        agy.display(),
        home.display()
    ));
    let acp = [
        "acp",
        "--gemini-dir",
        "/profile",
        "--app-data-dir",
        "antigravity-acp",
    ];
    let mut args = vec!["agy"];
    args.extend(acp);
    let output = run(&sandbox, &args);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert_eq!(sandbox.fake_note("antigravity-cli.args"), acp.join("\n"));
    assert!(
        sandbox.fake_note("acctA.args").is_empty(),
        "no refresh, no pick"
    );
    assert!(sandbox.decision_log().is_empty());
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

    // Before, the host got acctA's own quota as agy printed it. Now the Gemini buckets show the mean over
    // both accounts and acctB's sooner five-hour reset; every other byte is agy's.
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
