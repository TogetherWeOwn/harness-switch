use std::fs;
use std::process::Output;

use crate::sandbox::Sandbox;

fn run(sandbox: &Sandbox, args: &[&str]) -> Output {
    sandbox
        .wrapper(&[])
        .stderr(std::process::Stdio::piped())
        .args(args)
        .output()
        .expect("run wrapper")
}

fn account_home(sandbox: &Sandbox, name: &str) -> std::path::PathBuf {
    sandbox.data.join("accounts").join(sandbox.cli).join(name)
}

#[test]
fn account_add_creates_the_home_and_runs_the_clis_login() {
    let sandbox = Sandbox::new("account-add");
    sandbox.install_fake_as_claude();
    let output = run(&sandbox, &["account", "add", "claude", "work"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let home = account_home(&sandbox, "work");
    assert!(home.is_dir());

    let login = sandbox.fake_note("login.txt");
    assert!(
        login.contains(&format!("home={}", home.display())),
        "{login}"
    );
    assert!(login.contains("args=auth login"), "{login}");
}

#[test]
fn every_added_account_shares_one_session_directory() {
    let sandbox = Sandbox::for_cli("account-shared", "codex");
    sandbox.install_fake_as("codex");
    for name in ["one", "two"] {
        assert_eq!(
            run(&sandbox, &["account", "add", "codex", name])
                .status
                .code(),
            Some(0)
        );
    }
    fs::write(
        account_home(&sandbox, "one")
            .join("sessions")
            .join("s.jsonl"),
        b"{}",
    )
    .expect("write via first account");
    assert!(
        account_home(&sandbox, "two")
            .join("sessions")
            .join("s.jsonl")
            .exists()
    );
}

#[test]
fn the_callers_config_dir_does_not_move_the_shared_session_directory() {
    let sandbox = Sandbox::for_cli("account-shared-env", "codex");
    sandbox.install_fake_as("codex");
    let bot = sandbox.home.join("bot");
    for (name, config_dir) in [("one", Some(&bot)), ("two", None)] {
        let mut add = sandbox.wrapper(&[]);
        if let Some(dir) = config_dir {
            add.env("CODEX_HOME", dir);
        }
        let output = add
            .args(["account", "add", "codex", name])
            .output()
            .expect("run wrapper");
        assert_eq!(output.status.code(), Some(0), "{name}");
    }
    let shared = fs::canonicalize(sandbox.home.join(".codex").join("sessions")).expect("shared");
    for name in ["one", "two"] {
        let sessions = account_home(&sandbox, name).join("sessions");
        assert_eq!(fs::canonicalize(sessions).expect("link"), shared, "{name}");
    }
    assert!(!bot.join("sessions").exists());
}

#[cfg(unix)]
#[test]
fn a_new_account_links_where_the_existing_accounts_already_do() {
    let sandbox = Sandbox::for_cli("account-shared-existing", "codex");
    sandbox.install_fake_as("codex");
    let earlier = sandbox.data.join("shared").join("codex").join("sessions");
    let old = account_home(&sandbox, "old");
    fs::create_dir_all(&earlier).expect("earlier shared dir");
    fs::create_dir_all(&old).expect("old home");
    std::os::unix::fs::symlink(&earlier, old.join("sessions")).expect("old link");
    assert_eq!(
        run(&sandbox, &["account", "add", "codex", "new"])
            .status
            .code(),
        Some(0)
    );
    assert_eq!(
        fs::canonicalize(account_home(&sandbox, "new").join("sessions")).expect("link"),
        fs::canonicalize(&earlier).expect("earlier")
    );
}

#[test]
fn adding_the_same_account_again_repeats_the_login_without_error() {
    let sandbox = Sandbox::new("account-again");
    sandbox.install_fake_as_claude();
    assert_eq!(
        run(&sandbox, &["account", "add", "claude", "work"])
            .status
            .code(),
        Some(0)
    );
    assert_eq!(
        run(&sandbox, &["account", "add", "claude", "work"])
            .status
            .code(),
        Some(0)
    );
    assert_eq!(
        sandbox
            .fake_note("login.txt")
            .matches("args=auth login")
            .count(),
        2
    );
}

#[test]
fn a_failed_login_is_reported_with_the_clis_exit_code() {
    let sandbox = Sandbox::new("account-login-fails");
    sandbox.install_fake_as_claude();
    let output = sandbox
        .wrapper(&[])
        .env("FAKE_LOGIN_EXIT", "5")
        .args(["account", "add", "claude", "work"])
        .output()
        .expect("run wrapper");
    assert_eq!(output.status.code(), Some(5));
}

#[test]
fn unsafe_account_names_are_rejected_before_anything_is_created() {
    let sandbox = Sandbox::new("account-bad-name");
    sandbox.install_fake_as_claude();
    for name in ["../evil", "default", ".hidden", "a b"] {
        let output = run(&sandbox, &["account", "add", "claude", name]);
        assert_eq!(output.status.code(), Some(1), "{name}");
    }
    assert!(!sandbox.data.exists());
    assert!(sandbox.fake_note("login.txt").is_empty());
}

#[test]
fn managed_accounts_join_the_pool_after_the_default_account() {
    let sandbox = Sandbox::new("account-pool");
    sandbox.install_fake_as_claude();
    for name in ["work", "alt"] {
        run(&sandbox, &["account", "add", "claude", name]);
    }
    let output = run(&sandbox, &["account", "list", "claude"]);
    let text = String::from_utf8_lossy(&output.stdout);
    let ids: Vec<_> = text.lines().filter_map(|l| l.split('\t').next()).collect();
    assert_eq!(ids, ["default", "alt", "work"], "{text}");
}

#[test]
fn the_default_account_can_be_left_out_of_the_pool() {
    let sandbox = Sandbox::new("account-no-default");
    sandbox.install_fake_as_claude();
    sandbox.write_raw_config("[claude]\ndefault_account = false\n");
    run(&sandbox, &["account", "add", "claude", "work"]);
    let output = run(&sandbox, &["account", "list", "claude"]);
    let text = String::from_utf8_lossy(&output.stdout);
    assert_eq!(text.lines().count(), 1, "{text}");
    assert!(text.starts_with("work\t"), "{text}");
}

#[test]
fn a_session_runs_on_a_managed_account() {
    let sandbox = Sandbox::new("account-run");
    sandbox.install_fake_as_claude();
    sandbox.write_raw_config("[claude]\ndefault_account = false\n");
    run(&sandbox, &["account", "add", "claude", "work"]);
    let output = run(&sandbox, &["claude", "-p", "hi"]);
    assert!(String::from_utf8_lossy(&output.stdout).starts_with("acct=work\n"));
}

#[test]
fn disable_and_enable_move_an_account_out_of_rotation_and_back_for_every_cli() {
    // agy keeps its sign-in in the system keychain on macOS and Windows, so it takes no added home there.
    let clis: &[&'static str] = if cfg!(target_os = "linux") {
        &["claude", "codex", "antigravity"]
    } else {
        &["claude", "codex"]
    };
    for &cli in clis {
        let sandbox = Sandbox::for_cli(&format!("account-disable-{cli}"), cli);
        sandbox.write_config(&["acctA", "acctB"]);
        let config = fs::read_to_string(&sandbox.config).expect("config");
        fs::write(sandbox.home_of("acctA").join("sign-in"), b"kept").expect("sign-in");
        let toggle = |verb: &str, name: &str| {
            let output = run(&sandbox, &["account", verb, cli, name]);
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            assert_eq!(output.status.code(), Some(0), "{cli} {verb}: {stderr}");
            stderr
        };
        let start = || run(&sandbox, &[cli, "hi"]);
        let picked = || {
            let stdout = String::from_utf8_lossy(&start().stdout).into_owned();
            stdout.lines().next().unwrap_or_default().to_owned()
        };

        let none_left = format!("no {cli} account takes new sessions now");
        assert!(!toggle("disable", "acctA").contains(&none_left), "{cli}");
        assert!(
            toggle("disable", "acctA").contains("already disabled"),
            "{cli}"
        );
        let list =
            String::from_utf8_lossy(&run(&sandbox, &["account", "list", cli]).stdout).into_owned();
        let flags: Vec<_> = list.lines().map(|l| l.split('\t').nth(2)).collect();
        assert_eq!(flags, [Some("disabled"), None], "{cli}: {list}");
        let status =
            String::from_utf8_lossy(&run(&sandbox, &["status", cli, "--json"]).stdout).into_owned();
        let status: serde_json::Value = serde_json::from_str(&status).expect("status json");
        let accounts = &status["clis"][0]["accounts"];
        assert_eq!(accounts[0]["disabled"], true, "{cli}");
        assert_eq!(accounts[0]["rank"], serde_json::Value::Null, "{cli}");
        assert_eq!(
            accounts[0]["headroom_percent"],
            serde_json::Value::Null,
            "{cli}: a launch refuses it, so status shows no room"
        );
        assert_eq!(accounts[1]["disabled"], false, "{cli}");
        assert!(accounts[1]["headroom_percent"].is_number(), "{cli}");
        let table = String::from_utf8_lossy(&run(&sandbox, &["status", cli]).stdout).into_owned();
        let headroom = table
            .lines()
            .map(|line| line.split_whitespace().collect::<Vec<_>>())
            .find(|cells| cells.get(1) == Some(&"acctA"))
            .and_then(|cells| cells.get(2).map(|cell| (*cell).to_owned()));
        assert_eq!(headroom.as_deref(), Some("disabled"), "{cli}: {table}");
        assert_eq!(picked(), "acct=acctB", "{cli}");
        assert_eq!(
            sandbox.usage_of("acctA").updated_at,
            0,
            "{cli}: nothing ran on acctA"
        );

        toggle("disable", "acctB");
        let refused = start();
        assert_eq!(refused.status.code(), Some(1), "{cli}");
        assert!(refused.stdout.is_empty(), "{cli}: nothing started");
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains(&format!(
                "no {cli} account takes new sessions (acctA disabled by you, acctB disabled by you)"
            )),
            "{cli}"
        );

        toggle("enable", "acctA");
        assert!(
            toggle("enable", "acctA").contains("already enabled"),
            "{cli}"
        );
        assert_eq!(picked(), "acct=acctA", "{cli}");
        assert_eq!(fs::read_to_string(&sandbox.config).expect("config"), config);
        assert!(sandbox.home_of("acctA").join("sign-in").is_file(), "{cli}");
        let unknown = run(&sandbox, &["account", "disable", cli, "nope"]);
        assert_eq!(unknown.status.code(), Some(1), "{cli}");

        toggle("enable", "acctB");
        sandbox.write_raw_config(&format!("{config}accounts.acctB.cordon = true\n"));
        assert!(
            toggle("disable", "acctA").contains(&none_left),
            "{cli}: the only other account is cordoned"
        );
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn with_only_a_fresh_home_directory_accounts_live_under_the_platform_app_dir() {
    let sandbox = Sandbox::new("account-platform-dirs");
    sandbox.install_fake_as_claude();
    let mut add = std::process::Command::new(crate::sandbox::wrapper_exe());
    sandbox.configure(&mut add);
    for var in [
        "HARNESS_SWITCH_CONFIG",
        "HARNESS_SWITCH_DATA_DIR",
        "HARNESS_SWITCH_STATE_DIR",
    ] {
        add.env_remove(var);
    }
    let output = add
        .args(["account", "add", "claude", "work"])
        .output()
        .expect("run wrapper");
    assert_eq!(output.status.code(), Some(0));
    let mut list = std::process::Command::new(crate::sandbox::wrapper_exe());
    sandbox.configure(&mut list);
    for var in [
        "HARNESS_SWITCH_CONFIG",
        "HARNESS_SWITCH_DATA_DIR",
        "HARNESS_SWITCH_STATE_DIR",
    ] {
        list.env_remove(var);
    }
    let output = list
        .args(["account", "list", "claude"])
        .output()
        .expect("list");
    let text = String::from_utf8_lossy(&output.stdout);
    let work = text
        .lines()
        .find(|l| l.starts_with("work\t"))
        .expect("work account");
    let home = work.split('\t').nth(1).expect("home column");
    assert!(
        home.starts_with(&sandbox.home.display().to_string()),
        "{home}"
    );
    assert!(home.ends_with("accounts/claude/work"), "{home}");
    assert!(
        text.contains(&format!(
            "default\t{}",
            sandbox.home.join(".claude").display()
        )),
        "{text}"
    );
}

#[test]
fn a_bots_own_config_dir_stays_its_default_home_and_keeps_its_transcripts() {
    use crate::sandbox::{Host, INITIALIZE, SESSION, line_of, user_message};

    let sandbox = Sandbox::new("bot-default-home");
    sandbox.install_fake_as_claude();
    let bot = sandbox.root.join("bot-config");
    let wrapper = || {
        let mut command = sandbox.wrapper(&[]);
        command
            .env("CLAUDE_CONFIG_DIR", &bot)
            .stderr(std::process::Stdio::piped());
        command
    };
    let added = wrapper()
        .args(["account", "add", "claude", "work"])
        .output()
        .expect("add");
    assert_eq!(added.status.code(), Some(0));
    assert!(!account_home(&sandbox, "work").join("projects").exists());

    let listed = wrapper()
        .args(["account", "list", "claude"])
        .output()
        .expect("list");
    let listed = String::from_utf8_lossy(&listed.stdout).into_owned();
    assert!(
        listed.contains(&format!("default\t{}\n", bot.display())),
        "{listed}"
    );

    sandbox.set_behavior("bot-config", "limited");
    let mut command = wrapper();
    command.args(sandbox.stream_args());
    let mut host = Host::start(command);
    host.send(&line_of(INITIALIZE));
    host.send(&user_message("Reply with just: ok"));
    host.read_until_type("result");
    host.finish();

    assert!(sandbox.fake_note("work.args").contains("--resume"));
    let transcript = fs::read_to_string(bot.join("projects").join(format!("{SESSION}.jsonl")))
        .unwrap_or_default();
    assert_eq!(transcript.lines().count(), 2, "{transcript}");
    assert!(!sandbox.home.join(".claude").join("projects").exists());
}

fn report(sandbox: &Sandbox, cli: &str) -> serde_json::Value {
    let output = run(sandbox, &["status", cli, "--json"]);
    let mut doc: serde_json::Value = serde_json::from_slice(&output.stdout).expect("status");
    doc["clis"][0].take()
}

#[test]
fn preference_is_per_cli_and_only_a_valid_replacement_changes_it() {
    let sandbox = Sandbox::new("prefer-cli");
    sandbox.write_config(&["acctA", "acctB"]);
    let config = fs::read_to_string(&sandbox.config).expect("config");
    let config = format!("{config}{}", config.replace("[claude]", "[codex]"));
    sandbox.write_raw_config(&config);
    let ok = |args: &[&str]| run(&sandbox, args).status.success();
    assert!(ok(&["account", "prefer", "claude", "acctA"]));
    assert!(ok(&["account", "prefer", "codex", "acctB"]));
    assert!(ok(&[
        "account",
        "prefer",
        "claude",
        "acctB",
        "--until",
        "2099-12-01T04:05:06+01:00"
    ]));
    for bad in [
        "yesterday",
        "2099-02-29T05:00:00Z",
        "2099-02-01T12:00:00",
        "2099-02-01T12:00:60Z",
        "2099-02-01 12:00:00Z",
        "2000-01-01T00:00:00Z",
    ] {
        assert!(!ok(&[
            "account", "prefer", "claude", "acctA", "--until", bad
        ]));
    }
    assert!(!ok(&["account", "prefer", "claude"]));
    assert!(!ok(&["account", "prefer", "claude", "missing"]));
    assert!(!ok(&["account", "prefer", "claude", "acctA", "--until"]));
    assert!(!ok(&["account", "unprefer", "claude", "acctB"]));
    let status = report(&sandbox, "claude");
    assert_eq!(
        status["preference"],
        serde_json::json!({
            "account":"acctB", "expires_at":"2099-12-01T03:05:06Z",
            "effective":true, "skipped_reason":null
        })
    );
    assert_eq!(status["next"]["reason"], "preference");
    assert!(
        run(&sandbox, &["claude", "-p", "hi"])
            .stdout
            .starts_with(b"acct=acctB\n")
    );
    for _ in 0..2 {
        assert!(ok(&["account", "unprefer", "claude"]));
    }
    assert!(report(&sandbox, "claude")["preference"].is_null());
    assert!(
        run(&sandbox, &["claude", "-p", "hi"])
            .stdout
            .starts_with(b"acct=acctA\n")
    );
    assert!(report(&sandbox, "codex")["preference"]["expires_at"].is_null());
    assert!(
        run(&sandbox, &["codex", "exec", "hi"])
            .stdout
            .starts_with(b"acct=acctB\n")
    );
    assert_eq!(fs::read_to_string(&sandbox.config).expect("config"), config);
}

#[test]
fn preference_yields_to_usage_and_recovers_without_being_set_again() {
    let sandbox = Sandbox::new("prefer-usage");
    sandbox.write_config(&["acctA", "acctB"]);
    let config = fs::read_to_string(&sandbox.config).expect("config");
    sandbox.write_raw_config(&format!("{config}new_session_max_used = 0.8\nstorm_starts_per_minute = 0\n[claude.accounts.acctB]\npriority = 1\n"));
    sandbox.prefer("acctB");
    let now = harness_switch::clock::now();
    for (used, reset, expected, skipped) in [
        (0.79, now + 3600, "acctB", None),
        (0.80, now + 3600, "acctA", Some("new_session_max_used")),
        (1.0, now + 3600, "acctA", Some("usage limit reached")),
        (1.0, now - 1, "acctB", None),
    ] {
        sandbox.seed("acctB", &[("five_hour", used, reset)], None);
        let status = report(&sandbox, "claude");
        assert_eq!(status["next"]["account"], expected);
        assert_eq!(status["preference"]["effective"], skipped.is_none());
        assert_eq!(status["preference"]["skipped_reason"].as_str(), skipped);
        let output = run(&sandbox, &["claude", "-p", "hi"]);
        assert!(
            output
                .stdout
                .starts_with(format!("acct={expected}\n").as_bytes())
        );
    }
    assert!(
        run(&sandbox, &["account", "disable", "claude", "acctB"])
            .status
            .success()
    );
    let text = run(&sandbox, &["status", "claude"]).stdout;
    let text = String::from_utf8_lossy(&text);
    assert!(
        text.contains("acctB until cleared, skipped (disabled by you)"),
        "{text}"
    );
    assert!(
        text.lines()
            .any(|line| line.contains("acctA") && line.contains("<- next"))
    );
    assert!(
        run(&sandbox, &["account", "enable", "claude", "acctB"])
            .status
            .success()
    );
    assert_eq!(report(&sandbox, "claude")["next"]["account"], "acctB");
}

#[cfg(unix)]
#[test]
fn account_add_reports_missing_unexecutable_and_bad_interpreter_clis_as_failed_starts() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    fn run_clean(home: &std::path::Path, path_env: &std::ffi::OsStr, cli: &str) -> Output {
        Command::new(crate::sandbox::wrapper_exe())
            .env_clear()
            .env("HOME", home)
            .env("PATH", path_env)
            .args(["account", "add", cli, "work"])
            .output()
            .expect("run wrapper")
    }

    let cases: &[(&str, Option<(&str, u32)>)] = &[
        ("missing", None),
        (
            "permission-denied",
            Some(("#!/bin/sh\necho 2.1.144\n", 0o644)),
        ),
        (
            "missing-interpreter",
            Some(("#!/nonexistent-hs-interpreter-check\necho 2.1.144\n", 0o755)),
        ),
    ];

    for (label, script) in cases {
        let sandbox = Sandbox::new(&format!("add-fail-start-{label}"));
        if let Some((body, mode)) = script {
            for bin in ["claude", "agy", "codex"] {
                let path = sandbox.bin.join(bin);
                fs::write(&path, body).expect("write broken cli");
                fs::set_permissions(&path, fs::Permissions::from_mode(*mode))
                    .expect("chmod broken cli");
            }
        }
        let path_env = sandbox.bin.as_os_str();

        let claude = run_clean(&sandbox.home.join("claude"), path_env, "claude");
        let claude_err = String::from_utf8_lossy(&claude.stderr);
        assert_eq!(
            claude.status.code(),
            Some(1),
            "{label} claude: {claude_err}"
        );
        assert!(
            claude_err.contains("claude --version did not answer"),
            "{label} claude: {claude_err}"
        );
        assert!(
            !claude_err.contains("added accounts need Claude Code"),
            "{label} claude misdiagnosed missing/unstartable CLI: {claude_err}"
        );

        let codex = run_clean(&sandbox.home.join("codex"), path_env, "codex");
        let codex_err = String::from_utf8_lossy(&codex.stderr);
        assert_eq!(codex.status.code(), Some(1), "{label} codex: {codex_err}");
        assert!(
            codex_err.contains("cannot start codex:"),
            "{label} codex: {codex_err}"
        );

        #[cfg(target_os = "linux")]
        {
            let agy = run_clean(&sandbox.home.join("agy"), path_env, "antigravity");
            let agy_err = String::from_utf8_lossy(&agy.stderr);
            assert_eq!(agy.status.code(), Some(1), "{label} agy: {agy_err}");
            assert!(
                agy_err.contains(
                    "cannot check agy's per-account home: agy conversations list did not answer"
                ),
                "{label} agy: {agy_err}"
            );
            assert!(
                !agy_err.contains("ignores --app_data_dir"),
                "{label} agy misdiagnosed missing/unstartable CLI: {agy_err}"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn account_add_keeps_real_cli_empty_output_and_nonzero_exit_distinct_from_failed_exec() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    for exit_code in [0, 1, 127] {
        let sandbox = Sandbox::new(&format!("add-real-empty-{exit_code}"));
        let body = format!("#!/bin/sh\nexit {exit_code}\n");
        for bin in ["claude", "agy", "codex"] {
            let path = sandbox.bin.join(bin);
            fs::write(&path, &body).expect("write stub cli");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod stub cli");
        }
        let path_env = format!("{}:/usr/bin:/bin", sandbox.bin.display());

        let claude = Command::new(crate::sandbox::wrapper_exe())
            .env_clear()
            .env("HOME", sandbox.home.join("claude"))
            .env("PATH", &path_env)
            .args(["account", "add", "claude", "work"])
            .output()
            .expect("run claude add");
        let claude_err = String::from_utf8_lossy(&claude.stderr);
        assert_eq!(
            claude.status.code(),
            Some(1),
            "exit {exit_code}: {claude_err}"
        );
        assert!(
            claude_err.contains("added accounts need Claude Code"),
            "exit {exit_code}: real claude with empty output must not look like failed exec: {claude_err}"
        );
        assert!(
            !claude_err.contains("did not answer"),
            "exit {exit_code}: {claude_err}"
        );

        let codex = Command::new(crate::sandbox::wrapper_exe())
            .env_clear()
            .env("HOME", sandbox.home.join("codex"))
            .env("PATH", &path_env)
            .args(["account", "add", "codex", "work"])
            .output()
            .expect("run codex add");
        let codex_err = String::from_utf8_lossy(&codex.stderr);
        assert_eq!(
            codex.status.code(),
            Some(exit_code),
            "exit {exit_code}: real codex exit code must pass through: {codex_err}"
        );
        assert!(
            !codex_err.contains("cannot start codex:"),
            "exit {exit_code}: {codex_err}"
        );

        #[cfg(target_os = "linux")]
        {
            let agy = Command::new(crate::sandbox::wrapper_exe())
                .env_clear()
                .env("HOME", sandbox.home.join("agy"))
                .env("PATH", &path_env)
                .args(["account", "add", "antigravity", "work"])
                .output()
                .expect("run agy add");
            let agy_err = String::from_utf8_lossy(&agy.stderr);
            assert_eq!(agy.status.code(), Some(1), "exit {exit_code}: {agy_err}");
            assert!(
                agy_err.contains("this agy version ignores --app_data_dir"),
                "exit {exit_code}: real agy with empty output must not look like failed exec: {agy_err}"
            );
            assert!(
                !agy_err.contains("did not answer"),
                "exit {exit_code}: {agy_err}"
            );
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn account_add_reports_enoexec_without_shell_fallback_and_preserves_path_and_observed_behavior() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    fn write_exec(path: &std::path::Path, bytes: &[u8], mode: u32) {
        fs::write(path, bytes).expect("write test binary");
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod test binary");
    }

    fn run_clean(
        home: &std::path::Path,
        path_env: &std::ffi::OsStr,
        cwd: Option<&std::path::Path>,
        args: &[&str],
    ) -> Output {
        let mut cmd = Command::new(crate::sandbox::wrapper_exe());
        cmd.env_clear()
            .env("HOME", home)
            .env("PATH", path_env)
            .args(args);
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        cmd.output().expect("run wrapper")
    }

    // Minimal ELF64 header targeting AArch64 (e_machine = 183) to trigger kernel ENOEXEC on x86_64
    // (or targeting x86_64 when running on aarch64).
    let wrong_machine: u16 = if cfg!(target_arch = "aarch64") {
        62
    } else {
        183
    };
    let mut wrong_elf = vec![0u8; 64];
    wrong_elf[0..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    wrong_elf[16..18].copy_from_slice(&2u16.to_le_bytes());
    wrong_elf[18..20].copy_from_slice(&wrong_machine.to_le_bytes());
    wrong_elf[20..24].copy_from_slice(&1u32.to_le_bytes());
    wrong_elf[52..54].copy_from_slice(&64u16.to_le_bytes());

    let marker_root = Sandbox::new("add-enoexec-markers");
    let sidefx_marker = marker_root.root.join("shell-ran");
    let sidefx_body = format!(
        "touch \"{}\"\necho \"2.1.144 (Claude Code)\"\n",
        sidefx_marker.display()
    );

    let cases: &[(&str, &[u8])] = &[
        ("empty-file", b""),
        ("no-shebang-shell-sidefx", sidefx_body.as_bytes()),
        ("wrong-arch-elf", &wrong_elf),
    ];

    for (label, bytes) in cases {
        let sandbox = Sandbox::new(&format!("add-enoexec-{label}"));
        for bin in ["claude", "agy", "codex"] {
            write_exec(&sandbox.bin.join(bin), bytes, 0o755);
        }
        let path_env = format!("{}:/usr/bin:/bin", sandbox.bin.display());
        let path_os = std::ffi::OsStr::new(&path_env);

        let claude = run_clean(
            &sandbox.home.join("claude"),
            path_os,
            None,
            &["account", "add", "claude", "work"],
        );
        let claude_err = String::from_utf8_lossy(&claude.stderr);
        assert_eq!(
            claude.status.code(),
            Some(1),
            "{label} claude: {claude_err}"
        );
        assert!(
            claude_err.contains("claude --version did not answer"),
            "{label} claude must report failed start on ENOEXEC: {claude_err}"
        );
        assert!(
            !claude_err.contains("added accounts need Claude Code"),
            "{label} claude misdiagnosed ENOEXEC: {claude_err}"
        );

        let agy = run_clean(
            &sandbox.home.join("agy"),
            path_os,
            None,
            &["account", "add", "antigravity", "work"],
        );
        let agy_err = String::from_utf8_lossy(&agy.stderr);
        assert_eq!(agy.status.code(), Some(1), "{label} agy: {agy_err}");
        assert!(
            agy_err.contains(
                "cannot check agy's per-account home: agy conversations list did not answer"
            ),
            "{label} agy must report failed start on ENOEXEC: {agy_err}"
        );
        assert!(
            !agy_err.contains("ignores --app_data_dir"),
            "{label} agy misdiagnosed ENOEXEC: {agy_err}"
        );

        let codex = run_clean(
            &sandbox.home.join("codex"),
            path_os,
            None,
            &["account", "add", "codex", "work"],
        );
        let codex_err = String::from_utf8_lossy(&codex.stderr);
        assert_eq!(
            codex.status.code(),
            Some(1),
            "{label} codex must fail with exit 1 on ENOEXEC: {codex_err}"
        );
        assert!(
            codex_err.contains("cannot start codex:") && codex_err.contains("Exec format error"),
            "{label} codex must report kernel ENOEXEC: {codex_err}"
        );
    }
    assert!(
        !sidefx_marker.exists(),
        "shebang-less executable must never execute under /bin/sh on spawn paths"
    );

    // PATH semantics matching std::process::Command::spawn:
    // 1. EACCES on first PATH entry continues to a valid executable later in PATH.
    let path_sb = Sandbox::new("add-path-semantics");
    let d1 = path_sb.root.join("d1");
    let d2 = path_sb.root.join("d2");
    fs::create_dir_all(&d1).expect("create d1");
    fs::create_dir_all(&d2).expect("create d2");
    write_exec(&d1.join("codex"), b"#!/bin/sh\nexit 9\n", 0o644);
    write_exec(&d2.join("codex"), b"#!/bin/sh\nexit 42\n", 0o755);
    let p_eacces = format!("{}:{}", d1.display(), d2.display());
    let out = run_clean(
        &path_sb.home.join("p1"),
        std::ffi::OsStr::new(&p_eacces),
        None,
        &["account", "add", "codex", "work"],
    );
    assert_eq!(
        out.status.code(),
        Some(42),
        "EACCES first PATH entry should fall through to valid second entry: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 2. ENOEXEC on first PATH entry stops immediately (does not skip to second entry).
    write_exec(&d1.join("codex"), b"", 0o755);
    let out = run_clean(
        &path_sb.home.join("p2"),
        std::ffi::OsStr::new(&p_eacces),
        None,
        &["account", "add", "codex", "work"],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "ENOEXEC first entry must stop: {stderr}"
    );
    assert!(
        stderr.contains("Exec format error"),
        "ENOEXEC first entry must report Exec format error: {stderr}"
    );

    // 3. An empty PATH is one empty entry, the current folder.
    let out = run_clean(
        &path_sb.home.join("p3"),
        std::ffi::OsStr::new(""),
        Some(&d2),
        &["account", "add", "codex", "work"],
    );
    assert_eq!(
        out.status.code(),
        Some(42),
        "empty PATH should resolve in cwd: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 4. Empty segment in non-empty PATH (":/nonexistent") searches cwd.
    let p_cwd = format!(":{}", path_sb.root.join("missing").display());
    let out = run_clean(
        &path_sb.home.join("p4"),
        std::ffi::OsStr::new(&p_cwd),
        Some(&d2),
        &["account", "add", "codex", "work"],
    );
    assert_eq!(
        out.status.code(),
        Some(42),
        "empty PATH segment should resolve in cwd: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Default-account foreground and observed claude runs start the CLI with the C library's
    // `execvp`. glibc's runs a file without a `#!` line through /bin/sh (e.g. Claude's npm
    // placeholder message). musl's reports ENOEXEC and runs nothing.
    let obs_sb = Sandbox::new("execvp-enoexec");
    write_exec(
        &obs_sb.bin.join("claude"),
        b"echo 'placeholder install help'\nexit 1\n",
        0o755,
    );
    let obs_path = format!("{}:/usr/bin:/bin", obs_sb.bin.display());
    let runs: [(&str, &[&str]); 2] = [
        ("foreground", &["claude", "-p", "hi"]),
        (
            "observed",
            &["claude", "-p", "hi", "--output-format", "stream-json"],
        ),
    ];
    for (label, args) in runs {
        let out = run_clean(
            &obs_sb.home.join(label),
            std::ffi::OsStr::new(&obs_path),
            None,
            args,
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let shown = format!("{label} claude -p: stdout={stdout} stderr={stderr}");
        if cfg!(target_env = "musl") {
            assert_eq!(out.status.code(), Some(127), "{shown}");
            assert!(stdout.is_empty(), "{shown}");
            assert!(
                stderr.contains("cannot start claude: Exec format error"),
                "{shown}"
            );
        } else {
            assert_eq!(out.status.code(), Some(1), "{shown}");
            assert!(stdout.contains("placeholder install help"), "{shown}");
        }
    }
}
