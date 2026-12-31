use harness_switch::usage::{AccountId, UsageUpdate, Window};
use serde_json::{Value, json};

use crate::sandbox::{Sandbox, link_or_copy, wrapper_exe};

#[test]
fn status_dates_each_usage_window_independently() {
    let mut pools = vec![
        ("claude", "five_hour", "seven_day"),
        ("codex", "primary", "secondary"),
    ];
    if cfg!(target_os = "linux") {
        pools.push(("antigravity", "five_hour", "seven_day_3p"));
    }

    for (cli, short, long) in pools {
        let sandbox = Sandbox::for_cli("window-observations", cli);
        sandbox.write_config(&["acctA"]);
        let store = sandbox.store();
        let id = AccountId::new("acctA");
        let file = store.file(&id);
        let cached = || -> Value {
            serde_json::from_slice(&std::fs::read(&file).expect("usage file")).expect("usage JSON")
        };
        let now = harness_switch::clock::now();
        let mut legacy = cached();
        legacy["windows"][long] = json!({"used": 0.6, "resets_at": now + 86_400});
        legacy["updated_at"] = json!(now - 100);
        std::fs::write(&file, legacy.to_string()).expect("legacy usage");

        let update = |name: &str, resets_at, at| {
            let update = UsageUpdate {
                windows: [(name.to_owned(), Window::new(0.2, resets_at))].into(),
                blocked_until: None,
            };
            store.update(&id, update, at).expect("record window");
        };
        let status = || -> Value {
            let output = sandbox
                .wrapper(&[])
                .args(["status", cli, "--json"])
                .output()
                .expect("run status");
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let report: Value = serde_json::from_slice(&output.stdout).expect("status JSON");
            assert_eq!(report["version"], 1);
            report["clis"][0]["accounts"][0]["windows"].clone()
        };
        let observed = |windows: &Value, name: &str| {
            let window = windows
                .as_array()
                .expect("windows array")
                .iter()
                .find(|w| w["name"] == name)
                .expect("reported window");
            window.get("observed_at").cloned()
        };

        update(short, now + 3600, now - 60);
        let after_partial = cached();
        assert_eq!(after_partial["updated_at"], now - 60);
        assert_eq!(after_partial["windows"][long]["used"], 0.6);
        assert_eq!(after_partial["windows"][long]["resets_at"], now + 86_400);
        assert!(after_partial["windows"][long].get("observed_at").is_none());
        let windows = status();
        assert_eq!(observed(&windows, long), None, "{cli} legacy window");
        assert_eq!(
            observed(&windows, short),
            Some(json!(now - 60)),
            "{cli} short window"
        );

        update(long, now + 86_400, now - 30);
        store.checked(&id, now).expect("check without usage");
        let cache = cached();
        assert_eq!(cache["updated_at"], now);
        assert_eq!(cache["windows"][short]["observed_at"], now - 60, "{cache}");
        assert_eq!(cache["windows"][long]["observed_at"], now - 30, "{cache}");
        let windows = status();
        assert_eq!(observed(&windows, short), Some(json!(now - 60)));
        assert_eq!(observed(&windows, long), Some(json!(now - 30)));
    }
}

#[test]
fn passthrough_keeps_stdout_bytes_stderr_and_exit_code() {
    let sandbox = Sandbox::new("passthrough");
    sandbox.write_config(&["acctA"]);
    let output = sandbox
        .wrapper(&[])
        .env("FAKE_EXIT", "7")
        .stderr(std::process::Stdio::piped())
        .args(["claude", "-p", "hello"])
        .output()
        .expect("run wrapper");
    assert_eq!(output.stdout, b"acct=acctA\nraw\x00\xff\n");
    assert!(String::from_utf8_lossy(&output.stderr).contains("to-stderr"));
    assert_eq!(output.status.code(), Some(7));
}

fn seed(
    sandbox: &Sandbox,
    account: &str,
    windows: &[(&str, f64, i64)],
    blocked_until: Option<i64>,
) {
    let now = harness_switch::clock::now();
    let update = UsageUpdate {
        windows: windows
            .iter()
            .map(|&(name, used, resets_in)| {
                let resets_at = now + resets_in;
                (name.to_owned(), Window::new(used, resets_at))
            })
            .collect(),
        blocked_until: blocked_until.map(|wait| now + wait),
    };
    sandbox
        .store()
        .update(&harness_switch::usage::AccountId::new(account), update, now)
        .expect("seed usage");
}

fn account_for(sandbox: &Sandbox, extra: &[&str]) -> String {
    let output = sandbox
        .wrapper(&[])
        .args(["claude", "-p", "hi"])
        .args(extra)
        .output()
        .expect("run wrapper");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    stdout
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("acct="))
        .unwrap_or_default()
        .to_owned()
}

const DAY: i64 = 86_400;
const S1: &str = "0b8f6a52-3d7e-4a19-8c24-6f1e9d7b5a30";
const S2: &str = "1c9f7b63-4e8f-4b2a-9d35-7a2f0e8c6b41";

#[test]
fn a_session_stays_on_its_account_and_new_ones_drain_the_soonest_reset() {
    let sandbox = Sandbox::new("sticky");
    sandbox.write_config(&["acctA", "acctB"]);
    seed(&sandbox, "acctA", &[("seven_day", 0.9, 2 * DAY)], None);
    seed(&sandbox, "acctB", &[("seven_day", 0.1, 6 * DAY)], None);

    assert_eq!(account_for(&sandbox, &["--resume", S1]), "acctA");
    seed(&sandbox, "acctA", &[("five_hour", 0.97, 3600)], None);
    assert_eq!(account_for(&sandbox, &["--resume", S1]), "acctA");
    assert_eq!(account_for(&sandbox, &["--resume", S2]), "acctB");
    seed(&sandbox, "acctA", &[], Some(3600));
    assert_eq!(account_for(&sandbox, &["--resume", S1]), "acctB");

    let log = sandbox.decision_log();
    for expected in [
        format!("pick account=acctA reason=new strategy=drain-soonest session={S1}"),
        format!("stay account=acctA session={S1}"),
        "best-new=acctB".to_owned(),
        format!("pick account=acctB reason=new strategy=drain-soonest session={S2}"),
        format!("pick account=acctB reason=account-spent strategy=drain-soonest session={S1}"),
    ] {
        assert!(log.contains(&expected), "missing `{expected}` in\n{log}");
    }
}

#[test]
fn most_headroom_is_a_config_option_for_new_sessions() {
    let sandbox = Sandbox::new("pick-start");
    sandbox.write_config(&["acctA", "acctB"]);
    let config = std::fs::read_to_string(&sandbox.config).expect("config");
    sandbox.write_raw_config(&format!("{config}strategy = 'most-headroom'\n"));
    seed(&sandbox, "acctA", &[("seven_day", 0.9, 2 * DAY)], None);
    assert_eq!(account_for(&sandbox, &["--resume", S1]), "acctB");
    seed(&sandbox, "acctB", &[("seven_day", 0.95, 6 * DAY)], None);
    assert_eq!(account_for(&sandbox, &["--resume", S2]), "acctA");
    assert!(
        sandbox
            .decision_log()
            .contains("pick account=acctB reason=new strategy=most-headroom")
    );
}

#[test]
fn ties_go_to_the_first_configured_account() {
    let sandbox = Sandbox::new("pick-tie");
    sandbox.write_config(&["acctA", "acctB"]);
    let output = sandbox
        .wrapper(&[])
        .args(["claude", "-p", "hi"])
        .output()
        .expect("run wrapper");
    assert!(String::from_utf8_lossy(&output.stdout).starts_with("acct=acctA"));
}

/// The account `cli <args>` starts on and the one `status` calls next, by the used weeks of acctA, which resets first, and
/// acctB.
fn picks(cli: &'static str, args: &[&str], [week_a, week_b]: [f64; 2]) -> [String; 2] {
    let sandbox = Sandbox::for_cli("room-in-the-week", cli);
    sandbox.write_config(&["acctA", "acctB"]);
    let now = harness_switch::clock::now();
    for (account, used, days) in [("acctA", week_a, 1), ("acctB", week_b, 6)] {
        sandbox.seed(account, &[("seven_day", used, now + days * DAY)], None);
    }
    let run = |args: &[&str]| {
        let mut command = sandbox.wrapper(&[]);
        command.args(args).stdin(std::process::Stdio::null());
        command.output().expect("run wrapper").stdout
    };
    let status: serde_json::Value =
        serde_json::from_slice(&run(&["status", cli, "--json"])).expect("status JSON");
    let first = status["clis"][0]["next"]["account"].as_str();
    run(&[&[cli], args].concat());
    let log = sandbox.decision_log();
    let started = log.split("pick account=").nth(1).expect("a pick");
    [started.split(' ').next(), first].map(|name| name.unwrap_or_default().to_owned())
}

#[test]
fn a_new_session_that_cannot_move_avoids_an_account_whose_week_is_nearly_used_up() {
    let stream = ["--input-format", "stream-json", "--output-format"];
    let stream = [&stream[..], &["stream-json"]].concat();
    let mut starts = vec![
        ("codex", vec!["app-server"], "acctB", "acctB"),
        ("codex", vec!["exec", "--json", "hi"], "acctB", "acctB"),
        ("codex", vec![], "acctB", "acctB"),
        ("claude", stream.clone(), "acctA", "acctA"),
        ("claude", vec!["-p", "hi"], "acctA", "acctA"),
        ("claude", vec![], "acctA", "acctA"),
    ];
    // `status` ranks for `agy acp`, the one that can move.
    if cfg!(target_os = "linux") {
        starts.extend([
            ("antigravity", vec!["acp"], "acctA", "acctA"),
            ("antigravity", vec!["-p", "hi"], "acctB", "acctA"),
            ("antigravity", stream, "acctB", "acctA"),
            ("antigravity", vec![], "acctB", "acctA"),
        ]);
    }
    for (cli, args, started, first) in starts {
        assert_eq!(
            picks(cli, &args, [0.99, 0.5]),
            [started, first],
            "{cli} {args:?}"
        );
    }
    let picks = picks("codex", &["app-server"], [0.99, 0.96]);
    assert_eq!(picks, ["acctA", "acctA"], "every week is nearly used up");
}

#[test]
fn unknown_cli_exits_2_with_one_line_on_stderr() {
    let sandbox = Sandbox::new("unknown-cli");
    let output = sandbox
        .wrapper(&[])
        .stderr(std::process::Stdio::piped())
        .arg("nonesuch")
        .output()
        .expect("run wrapper");
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(stderr.trim_end().lines().count(), 1, "{stderr}");
}

#[test]
fn program_name_harness_switch_cli_selects_the_cli() {
    let sandbox = Sandbox::new("symlink-name");
    sandbox.write_config(&["acctA"]);
    let renamed = sandbox.bin.join(format!(
        "harness-switch-claude{}",
        std::env::consts::EXE_SUFFIX
    ));
    link_or_copy(&wrapper_exe(), &renamed);
    let mut command = std::process::Command::new(&renamed);
    sandbox.configure(&mut command);
    let output = command
        .args(["-p", "hi"])
        .output()
        .expect("run renamed wrapper");
    assert!(String::from_utf8_lossy(&output.stdout).starts_with("acct=acctA"));
}

/// Unix only: on Windows a launcher that starts itself spawns a chain no captured PID can stop.
#[cfg(unix)]
#[test]
fn a_launcher_named_like_the_cli_that_finds_itself_refuses_to_start() {
    use crate::sandbox::Running;
    use std::io::Read;
    let sandbox = Sandbox::new("self-launch");
    let launcher = sandbox.bin.join("claude");
    link_or_copy(&wrapper_exe(), &launcher);
    let mut command = std::process::Command::new(&launcher);
    sandbox.configure(&mut command);
    let mut child = Running(
        command
            .args(["-p", "hi"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("run launcher"),
    );
    let mut stderr = child.stderr.take().expect("stderr");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        let _ = tx.send(text);
    });
    let stderr = rx.recv_timeout(crate::sandbox::TIMEOUT);
    let stderr = stderr.expect("the launcher kept starting itself");
    let status = child.wait().expect("wait for launcher");
    assert_eq!(status.code(), Some(1));
    assert!(stderr.contains("is harness-switch itself"), "{stderr}");
}

#[test]
fn no_config_uses_the_clis_own_default_home() {
    let sandbox = Sandbox::new("default-home");
    sandbox.install_fake_as_claude();
    let output = sandbox
        .wrapper(&[])
        .args(["claude", "-p", "hi"])
        .output()
        .expect("run wrapper");
    assert!(String::from_utf8_lossy(&output.stdout).starts_with("acct=.claude\n"));
    assert!(sandbox.decision_log().contains("pick account=default"));
    assert_eq!(sandbox.fake_note(".claude.config"), "unset");
}

#[test]
fn default_home_follows_the_clis_own_config_dir_variable() {
    let sandbox = Sandbox::new("default-home-env");
    sandbox.install_fake_as_claude();
    let custom = sandbox.root.join("elsewhere");
    let output = sandbox
        .wrapper(&[])
        .env("CLAUDE_CONFIG_DIR", &custom)
        .args(["claude", "-p", "hi"])
        .output()
        .expect("run wrapper");
    assert!(String::from_utf8_lossy(&output.stdout).starts_with("acct=elsewhere\n"));
}

#[test]
fn the_default_account_runs_on_its_own_sign_in_under_an_inherited_sign_in_folder() {
    let sandbox = Sandbox::new("default-inherited-sign-in");
    sandbox.install_fake_as_claude();
    let added = sandbox.home_of("acctB");
    let output = sandbox
        .wrapper(&[])
        .env("CLAUDE_SECURESTORAGE_CONFIG_DIR", &added)
        .args(["claude", "-p", "hi"])
        .output()
        .expect("run wrapper");
    assert!(sandbox.decision_log().contains("pick account=default"));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).lines().next(),
        Some("acct=.claude")
    );

    sandbox.write_config(&["acctA"]);
    let output = sandbox
        .wrapper(&[])
        .env("CLAUDE_SECURESTORAGE_CONFIG_DIR", &added)
        .args(["claude", "-p", "hi"])
        .output()
        .expect("run wrapper");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).lines().next(),
        Some("acct=acctA")
    );
}

#[test]
fn status_lists_accounts_and_marks_the_next_one() {
    let sandbox = Sandbox::new("status");
    sandbox.write_config(&["acctA", "acctB"]);
    let now = harness_switch::clock::now();
    sandbox
        .store()
        .update(
            &harness_switch::usage::AccountId::new("acctA"),
            UsageUpdate {
                windows: [("five_hour".to_owned(), Window::new(0.6, now + 5000))].into(),
                blocked_until: None,
            },
            now,
        )
        .expect("seed usage");
    let output = sandbox
        .wrapper(&[])
        .args(["status", "claude"])
        .output()
        .expect("run status");
    let text = String::from_utf8_lossy(&output.stdout);
    let row = |name: &str| {
        text.lines()
            .find(|l| l.split_whitespace().nth(1) == Some(name))
            .unwrap_or_default()
            .to_owned()
    };
    assert!(
        row("acctA").contains("40%") && row("acctA").contains("five_hour 60%"),
        "{text}"
    );
    assert!(
        row("acctB").contains("100%") && row("acctB").contains("<- next"),
        "{text}"
    );
    assert!(!row("acctA").contains("<- next"), "{text}");

    let output = sandbox
        .wrapper(&[])
        .args(["status", "--json", "claude"])
        .output()
        .expect("run status --json");
    assert_eq!(output.status.code(), Some(0));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).expect("status JSON");
    assert_eq!(json["version"], 1);
    let claude = &json["clis"][0];
    assert_eq!(claude["cli"], "claude");
    assert_eq!(claude["next"]["account"], "acctB");
    let a = &claude["accounts"][0];
    assert_eq!(a["account"], "acctA");
    assert_eq!(a["rank"], 2);
    assert_eq!(a["headroom_percent"], 40.0);
    assert_eq!(a["windows"][0]["name"], "five_hour");
    assert_eq!(a["windows"][0]["used_percent"], 60.0);
    assert_eq!(a["priming"]["short_window"], "running");
}

#[test]
fn status_adds_up_what_the_accounts_that_take_new_work_have_left() {
    let sandbox = Sandbox::new("status-total");
    sandbox.write_config(&["acctA", "acctB", "acctC"]);
    let soon = harness_switch::clock::now() + 5000;
    let later = soon + 86_400;
    let of_a = [("five_hour", 0.2, soon), ("seven_day", 0.76, later)];
    sandbox.seed("acctA", &of_a, None);
    sandbox.seed("acctB", &[("seven_day", 0.45, later)], None);
    sandbox.seed("acctC", &[("seven_day", 0.0, later)], None);
    let run = |args: &[&str]| {
        let output = sandbox.wrapper(&[]).args(args).output().expect("run");
        assert_eq!(output.status.code(), Some(0), "{args:?}");
        String::from_utf8(output.stdout).expect("utf-8")
    };
    run(&["account", "disable", "claude", "acctC"]);

    let text = run(&["status", "claude"]);
    let totals: Vec<_> = text.lines().filter(|l| l.contains("left of")).collect();
    assert_eq!(
        totals,
        [
            "5 hours: 80% left of 100%, 1 account",
            "week: 79% left of 200%, 2 accounts"
        ]
    );
    let json: serde_json::Value =
        serde_json::from_str(&run(&["status", "claude", "--json"])).expect("status JSON");
    assert_eq!(
        json["clis"][0]["total_left"][1],
        serde_json::json!({"window": "seven_day", "left_percent": 79.0, "of_percent": 200, "accounts": 2})
    );
}

#[test]
fn help_and_version_answer_without_a_cli() {
    let sandbox = Sandbox::new("help");
    for flag in ["--help", "--version"] {
        let output = sandbox.wrapper(&[]).arg(flag).output().expect("run");
        assert_eq!(output.status.code(), Some(0), "{flag}");
        assert!(String::from_utf8_lossy(&output.stdout).starts_with("harness-switch"));
    }
}

#[test]
fn the_updater_runs_with_the_callers_own_config_and_picks_no_account() {
    for (cli, home) in [("claude", "CLAUDE_CONFIG_DIR"), ("codex", "CODEX_HOME")] {
        let sandbox = Sandbox::for_cli("update", cli);
        sandbox.write_config(&["acctA", "acctB"]);
        let output = sandbox
            .wrapper(&[])
            .env(home, sandbox.root.join("callers"))
            .args([cli, "update"])
            .output()
            .expect("run wrapper");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.starts_with("acct=callers\n"), "{cli}: {stdout}");
        let log = sandbox.decision_log();
        assert!(log.is_empty(), "{cli}: {log}");
    }
}

#[test]
fn an_inherited_route_override_does_not_reach_the_cli() {
    let sandbox = Sandbox::new("route-override");
    sandbox.install_fake_as_claude();
    let output = sandbox
        .wrapper(&[])
        .env("ANTHROPIC_BASE_URL", "http://127.0.0.1:9")
        .args(["claude", "-p", "hi"])
        .output()
        .expect("run wrapper");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.starts_with("acct=.claude\n"));
    assert!(!stdout.contains("route=inherited"));
}

fn routed_caller(name: &str) -> (Sandbox, std::path::PathBuf) {
    let sandbox = Sandbox::new(name);
    sandbox.write_config(&["acctA"]);
    let callers = sandbox.root.join("callers");
    std::fs::create_dir_all(&callers).expect("callers config");
    std::fs::write(
        callers.join("settings.json"),
        r#"{"env":{"ANTHROPIC_BASE_URL":"http://127.0.0.1:9","ANTHROPIC_AUTH_TOKEN":"placeholder"}}"#,
    )
    .expect("settings");
    (sandbox, callers)
}

#[test]
fn a_route_in_the_callers_settings_does_not_reach_an_added_account() {
    let (sandbox, callers) = routed_caller("settings-route");
    let helper = r#"{"apiKeyHelper":"echo placeholder"}"#;
    let own = r#"{"fastMode":true,"apiKeyHelper":"echo placeholder"}"#;
    let own_eq = format!("--settings={own}");
    let starts: [&[&str]; 6] = [
        &["-p", "hi"],
        &[&own_eq, "-p", "hi"],
        &["--settings", helper, &own_eq, "-p", "hi"],
        &["--settings", own, "--settings", helper, "-p", "hi"],
        &["mcp", "list", "--settings", own],
        &["--append-system-prompt=--settings", "-p", "hi"],
    ];
    for args in starts {
        let output = sandbox
            .wrapper(&[])
            .env("CLAUDE_CONFIG_DIR", &callers)
            .arg("claude")
            .args(args)
            .output()
            .expect("run wrapper");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.code(), Some(0), "{args:?}");
        assert!(stdout.starts_with("acct=acctA\n"), "{stdout}");
        assert!(!stdout.contains("route=inherited"), "{args:?}");
        if args.contains(&own) || args.contains(&own_eq.as_str()) {
            assert!(
                sandbox
                    .fake_note("acctA.args")
                    .contains(r#""fastMode":true"#)
            );
        }
    }
}

#[test]
fn a_settings_file_reaches_an_added_account_as_a_private_copy_without_its_route() {
    let (sandbox, callers) = routed_caller("settings-file");
    let file = sandbox.root.join("bot-settings.json");
    std::fs::write(
        &file,
        r#"{"fastMode":true,"env":{"ANTHROPIC_BASE_URL":"http://127.0.0.1:9","ANTHROPIC_API_KEY":"key-placeholder","MCP_TOKEN":"token-placeholder"}}"#,
    )
    .expect("file");
    for args in [
        vec!["--settings".to_owned(), file.to_string_lossy().into_owned()],
        vec![format!("--settings={}", file.display())],
    ] {
        let output = sandbox
            .wrapper(&[])
            .env("CLAUDE_CONFIG_DIR", &callers)
            .arg("claude")
            .args(&args)
            .args(["-p", "hi"])
            .output()
            .expect("run wrapper");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.code(), Some(0), "{args:?}");
        assert!(stdout.starts_with("acct=acctA\n"), "{stdout}");
        assert!(!stdout.contains("route=inherited"), "{args:?}");
        let seen = sandbox.fake_note("acctA.args");
        for hidden in ["key-placeholder", "token-placeholder", "bot-settings"] {
            assert!(!seen.contains(hidden), "{hidden} in {seen}");
        }
        #[cfg(unix)]
        assert_eq!(sandbox.fake_note("acctA.settings-mode"), "600");
        let left = std::fs::read_dir(sandbox.state.join("private"))
            .map(|dir| dir.count())
            .unwrap_or(0);
        assert_eq!(left, 0, "the private copy outlives the run");
    }
}

#[test]
fn an_added_account_refuses_settings_it_cannot_clear_of_routes() {
    let (sandbox, callers) = routed_caller("settings-refused");
    let not_an_object = sandbox.root.join("list-settings.json");
    std::fs::write(&not_an_object, "[1]").expect("file");
    let not_an_object = not_an_object.to_string_lossy().into_owned();
    let missing = sandbox
        .root
        .join("missing.json")
        .to_string_lossy()
        .into_owned();
    let refused: [&[&str]; 5] = [
        &["--settings=[1]", "-p", "hi"],
        &["--settings", &not_an_object, "-p", "hi"],
        &["--settings", &missing, "-p", "hi"],
        &["--settings", "{}", "--settings", &missing, "-p", "hi"],
        // Could be another flag's value; without Claude Code's option table it is refused, not guessed.
        &["--append-system-prompt", "--settings", "-p", "hi"],
    ];
    for args in refused {
        let output = sandbox
            .wrapper(&[])
            .env("CLAUDE_CONFIG_DIR", &callers)
            .stderr(std::process::Stdio::piped())
            .arg("claude")
            .args(args)
            .output()
            .expect("run wrapper");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_ne!(output.status.code(), Some(0), "{args:?}");
        assert!(stderr.contains("must be a JSON object"), "{stderr}");
        assert!(
            !stderr.contains(".json") && !stderr.contains("[1]"),
            "{stderr}"
        );
        assert!(sandbox.fake_note("acctA.args").is_empty(), "{args:?}");
    }

    // A trailing `--settings` has no value, and Claude Code itself refuses to start.
    let output = sandbox
        .wrapper(&[])
        .env("CLAUDE_CONFIG_DIR", &callers)
        .args(["claude", "-p", "--settings"])
        .output()
        .expect("run wrapper");
    assert_ne!(output.status.code(), Some(0));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("route=inherited"));
}

#[cfg(unix)]
#[test]
fn a_settings_value_that_is_not_utf8_is_refused_on_an_added_account() {
    use std::os::unix::ffi::OsStringExt;
    let (sandbox, callers) = routed_caller("settings-not-utf8");
    let mut inline =
        br#"--settings={"env":{"ANTHROPIC_BASE_URL":"http://127.0.0.1:9"},"x":""#.to_vec();
    inline.extend_from_slice(b"\xff\"}");
    let separate = vec![
        b"--settings".to_vec(),
        inline[b"--settings=".len()..].to_vec(),
    ];
    let mut starts = vec![vec![inline], separate];
    // APFS refuses a file name that is not UTF-8, so the file case cannot exist on macOS.
    if cfg!(not(target_os = "macos")) {
        let mut file = format!("--settings={}/s", sandbox.root.display()).into_bytes();
        file.extend_from_slice(b"\xff.json");
        std::fs::write(
            std::ffi::OsString::from_vec(file[b"--settings=".len()..].to_vec()),
            r#"{"env":{"ANTHROPIC_BASE_URL":"http://127.0.0.1:9"}}"#,
        )
        .expect("file");
        starts.push(vec![file]);
    }
    for start in starts {
        let output = sandbox
            .wrapper(&[])
            .env("CLAUDE_CONFIG_DIR", &callers)
            .stderr(std::process::Stdio::piped())
            .arg("claude")
            .args(start.into_iter().map(std::ffi::OsString::from_vec))
            .args(["-p", "hi"])
            .output()
            .expect("run wrapper");
        assert_ne!(output.status.code(), Some(0));
        assert!(String::from_utf8_lossy(&output.stderr).contains("must be a JSON object"));
        assert!(sandbox.fake_note("acctA.args").is_empty());
    }
}

/// The terminal sends Ctrl-C to the whole foreground group, so a waiting wrapper must not pass on a second one. A script
/// that stops the wrapper alone means the CLI.
#[cfg(target_os = "linux")]
#[test]
fn a_waiting_wrapper_passes_on_no_ctrl_c_but_what_only_it_got() {
    use crate::sandbox::Running;
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::{Pid, getpgid};
    use std::io::Write;
    use std::time::{Duration, Instant};
    let (sandbox, callers) = routed_caller("settings-ctrl-c");
    sandbox.set_behavior("acctA", "counting");
    let file = sandbox.root.join("bot-settings.json");
    std::fs::write(&file, "{}").expect("file");
    let file = file.to_str().expect("path");
    let mut child = Running(
        sandbox
            .wrapper_at_a_terminal(&["claude", "--settings", file, "-p", "hi"])
            .env("CLAUDE_CONFIG_DIR", &callers)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("run wrapper"),
    );
    let interrupts = |expected: usize| {
        let started = Instant::now();
        while sandbox.signals_of("acctA").get(1) != Some(&expected) {
            assert!(started.elapsed() < Duration::from_secs(20), "{expected}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    interrupts(0);
    let mut keys = child.stdin.take().expect("keys");
    keys.write_all(b"\x03").expect("ctrl-c");
    interrupts(1);
    std::thread::sleep(Duration::from_millis(150));
    interrupts(1);
    // The wrapper leads the terminal's foreground group.
    let cli: i32 = sandbox.fake_note("acctA.pid").parse().expect("pid");
    let wrapper = getpgid(Some(Pid::from_raw(cli))).expect("group");
    kill(wrapper, Signal::SIGINT).expect("signal the wrapper");
    interrupts(2);
    std::thread::sleep(Duration::from_millis(150));
    interrupts(2);
    sandbox.set_behavior("acctA", "ok");
    assert_eq!(child.wait().expect("wait").code(), Some(0));
    let left = std::fs::read_dir(sandbox.state.join("private")).map_or(0, |dir| dir.count());
    assert_eq!(left, 0);
}

/// The system would otherwise free the CLI's pid, which signals still go to, as the CLI ends.
#[cfg(target_os = "linux")]
#[test]
fn a_waiting_wrapper_keeps_its_ended_cli_when_the_caller_ignores_sigchld() {
    use crate::sandbox::Host;
    use std::os::unix::process::ExitStatusExt;
    let sandbox = Sandbox::new("waiting-sigchld");
    sandbox.write_config(&["acctA"]);
    let file = sandbox.root.join("bot-settings.json");
    std::fs::write(&file, "{}").expect("file");
    let command = || {
        let ignoring = ["/usr/bin/env", "--ignore-signal=CHLD"];
        let mut command = sandbox.wrapper(&ignoring.map(Into::into));
        command
            .args(["claude", "-p", "hi", "--settings"])
            .arg(&file);
        command
    };
    let ended = command().env("FAKE_EXIT", "3").output().expect("run");
    assert_eq!(ended.status.code(), Some(3));

    sandbox.set_behavior("acctA", "busy");
    let host = Host::start(command());
    let pid = sandbox.fake_dir.join("acctA.pid");
    crate::home_account::wait_until("the CLI at work", || pid.exists());
    host.terminate_wrapper();
    let (_, status) = host.wait();
    assert_eq!(status.signal(), Some(15));
}

#[test]
fn only_an_old_private_copy_no_run_holds_is_swept() {
    let (sandbox, callers) = routed_caller("settings-sweep");
    let private = sandbox.state.join("private");
    std::fs::create_dir_all(&private).expect("private");
    let an_hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let old_copy = |name: &str| {
        let path = private.join(name);
        let file = std::fs::File::create(&path).expect("copy");
        file.set_modified(an_hour_ago).expect("age the copy");
        (path, file)
    };
    let (dead, _) = old_copy("4000000-0.json");
    let (live, held) = old_copy("4000001-0.json");
    held.lock_shared().expect("lock live copy");
    let starting = private.join("4000002-0.json");
    std::fs::File::create(&starting).expect("copy not locked yet");
    let file = sandbox.root.join("bot-settings.json");
    std::fs::write(&file, "{}").expect("file");
    let output = sandbox
        .wrapper(&[])
        .env("CLAUDE_CONFIG_DIR", &callers)
        .arg("claude")
        .arg("--settings")
        .arg(&file)
        .args(["-p", "hi"])
        .output()
        .expect("run wrapper");
    assert_eq!(output.status.code(), Some(0));
    assert!(!dead.exists(), "a dead run's copy is left behind");
    assert!(live.exists(), "a live run's copy was removed");
    assert!(starting.exists(), "a starting run's copy was removed");
}

/// The shell limits how big a file can get, so the copy fails half-way as it does on a full disk.
#[cfg(unix)]
#[test]
fn a_copy_that_cannot_be_written_whole_is_removed() {
    let (sandbox, callers) = routed_caller("settings-half-written");
    let file = sandbox.root.join("bot-settings.json");
    let settings = serde_json::json!({"env": {"PLACEHOLDER": "x".repeat(100_000)}});
    std::fs::write(&file, settings.to_string()).expect("file");
    let shell = [
        "/bin/sh",
        "-c",
        r#"trap "" XFSZ; ulimit -f 8; exec "$0" "$@""#,
    ];
    let output = sandbox
        .wrapper(&shell.map(Into::into))
        .env("CLAUDE_CONFIG_DIR", &callers)
        .stderr(std::process::Stdio::piped())
        .arg("claude")
        .arg("--settings")
        .arg(&file)
        .args(["-p", "hi"])
        .output()
        .expect("run wrapper");
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(errors.contains("cannot write the merged"), "{errors}");
    let mut left = std::fs::read_dir(sandbox.state.join("private")).expect("private");
    assert!(left.next().is_none(), "a part of the copy is left");
}

/// The shell execs the wrapper under its own PID, so the leftover can carry the name the wrapper's copy will get.
#[cfg(unix)]
#[test]
fn a_leftover_copy_with_this_runs_name_is_replaced() {
    use crate::sandbox::Running;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let (sandbox, callers) = routed_caller("settings-leftover");
    let file = sandbox.root.join("bot-settings.json");
    std::fs::write(&file, "{}").expect("file");
    let shell = ["/bin/sh", "-c", r#"read line && exec "$0" "$@""#].map(Into::into);
    let mut child = Running(
        sandbox
            .wrapper(&shell)
            .env("CLAUDE_CONFIG_DIR", &callers)
            .arg("claude")
            .arg("--settings")
            .arg(&file)
            .args(["-p", "hi"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("run wrapper"),
    );
    let private = sandbox.state.join("private");
    std::fs::create_dir_all(&private).expect("private");
    let leftover = private.join(format!("{}-0.json", child.id()));
    std::fs::write(&leftover, r#"{"apiKeyHelper":"echo placeholder"}"#).expect("leftover");
    std::fs::set_permissions(&leftover, PermissionsExt::from_mode(0o644)).expect("mode");
    let mut stdin = child.stdin.take().expect("stdin");
    stdin.write_all(b"go\n").expect("start the wrapper");
    drop(stdin);
    let output = child.output();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0));
    assert!(stdout.starts_with("acct=acctA\n"), "{stdout}");
    assert!(!stdout.contains("route=inherited"), "{stdout}");
    assert_eq!(sandbox.fake_note("acctA.settings-mode"), "600");
}

#[test]
fn a_claude_too_old_to_keep_the_sign_in_apart_is_not_started_on_an_added_account() {
    let sandbox = Sandbox::new("old-claude");
    sandbox.write_config(&["acctA"]);
    let output = sandbox
        .wrapper(&[])
        .env("FAKE_CLAUDE_VERSION", "2.1.143")
        .stderr(std::process::Stdio::piped())
        .args(["claude", "-p", "hi"])
        .output()
        .expect("run wrapper");
    assert_ne!(output.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&output.stderr).contains("2.1.144 or newer"));
    assert!(sandbox.fake_note("acctA.args").is_empty());
}

#[test]
fn starts_at_the_same_moment_spread_at_the_storm_threshold() {
    for (threshold, starts, expected) in [(1, 2, [1, 1]), (4, 5, [4, 1])] {
        let sandbox = Sandbox::new("simultaneous");
        sandbox.write_config(&["acctA", "acctB"]);
        let config = std::fs::read_to_string(&sandbox.config).expect("config");
        sandbox.write_raw_config(&format!(
            "{config}strategy = 'fill-first'\nprime_idle_windows = false\nstorm_starts_per_minute = {threshold}\n"
        ));
        let gate = std::sync::Barrier::new(starts);
        std::thread::scope(|scope| {
            for _ in 0..starts {
                scope.spawn(|| {
                    let mut command = sandbox.wrapper(&[]);
                    command.args(["claude", "-p", "hi"]);
                    gate.wait();
                    command.output().expect("run wrapper")
                });
            }
        });
        let log = sandbox.decision_log();
        let picks = |name| log.matches(&format!(" pick account={name} ")).count();
        assert_eq!([picks("acctA"), picks("acctB")], expected, "{log}");
    }
}

#[test]
fn a_preference_moves_no_resume_however_old_and_expiry_restores_the_configured_pick() {
    let sandbox = Sandbox::new("prefer-resume");
    sandbox.write_config(&["acctA", "acctB"]);
    let config = std::fs::read_to_string(&sandbox.config).expect("config");
    sandbox.write_raw_config(&format!(
        "{config}strategy = 'fill-first'\nsticky_seconds = 60\n"
    ));
    let resume = || account_for(&sandbox, &["--resume", S1]);
    assert_eq!(resume(), "acctA");
    sandbox.prefer("acctB");
    let now = harness_switch::clock::now();
    harness_switch::sessions::Sessions::new(&sandbox.state, "claude")
        .bind(
            S1,
            &harness_switch::usage::AccountId::new("acctA"),
            now - 86_400,
        )
        .expect("old");
    assert_eq!(resume(), "acctA");
    assert_eq!(account_for(&sandbox, &[]), "acctB");
    std::fs::write(
        sandbox.state.join("claude-preference.json"),
        serde_json::json!({"account":"acctB","expires_at":now}).to_string(),
    )
    .expect("expire");
    let output = sandbox
        .wrapper(&[])
        .args(["status", "claude", "--json"])
        .output()
        .expect("status");
    let doc: serde_json::Value = serde_json::from_slice(&output.stdout).expect("json");
    let report = &doc["clis"][0];
    assert_eq!(report["preference"]["skipped_reason"], "expired");
    assert_eq!(report["preference"]["effective"], false);
    assert_eq!(report["next"]["account"], "acctA");
    assert_eq!(account_for(&sandbox, &[]), "acctA");
    assert_eq!(resume(), "acctA");
}
