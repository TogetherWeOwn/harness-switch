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

/// A bot that sets its own `CLAUDE_CONFIG_DIR` keeps that folder as its `default` account and as the home of its
/// transcripts, even when its session moves to an added account.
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
