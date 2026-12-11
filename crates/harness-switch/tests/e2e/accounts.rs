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
    sandbox.data.join("accounts").join("claude").join(name)
}

#[test]
fn account_add_creates_the_home_links_shared_sessions_and_runs_the_clis_login() {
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
    let shared = sandbox.home.join(".claude").join("projects");
    assert!(shared.is_dir());
    fs::write(shared.join("session.jsonl"), b"{}").expect("write through shared dir");
    assert!(
        home.join("projects").join("session.jsonl").exists(),
        "projects/ must resolve to the shared directory"
    );

    let login = sandbox.fake_note("login.txt");
    assert!(
        login.contains(&format!("home={}", home.display())),
        "{login}"
    );
    assert!(login.contains("args=auth login"), "{login}");
}

#[test]
fn every_added_account_shares_one_session_directory() {
    let sandbox = Sandbox::new("account-shared");
    sandbox.install_fake_as_claude();
    for name in ["one", "two"] {
        assert_eq!(
            run(&sandbox, &["account", "add", "claude", name])
                .status
                .code(),
            Some(0)
        );
    }
    fs::write(
        account_home(&sandbox, "one")
            .join("projects")
            .join("s.jsonl"),
        b"{}",
    )
    .expect("write via first account");
    assert!(
        account_home(&sandbox, "two")
            .join("projects")
            .join("s.jsonl")
            .exists()
    );
}

#[test]
fn the_callers_config_dir_does_not_move_the_shared_session_directory() {
    let sandbox = Sandbox::new("account-shared-env");
    sandbox.install_fake_as_claude();
    let bot = sandbox.home.join("bot");
    for (name, config_dir) in [("one", Some(&bot)), ("two", None)] {
        let mut add = sandbox.wrapper(&[]);
        if let Some(dir) = config_dir {
            add.env("CLAUDE_CONFIG_DIR", dir);
        }
        let output = add
            .args(["account", "add", "claude", name])
            .output()
            .expect("run wrapper");
        assert_eq!(output.status.code(), Some(0), "{name}");
    }
    let shared = fs::canonicalize(sandbox.home.join(".claude").join("projects")).expect("shared");
    for name in ["one", "two"] {
        let projects = account_home(&sandbox, name).join("projects");
        assert_eq!(fs::canonicalize(projects).expect("link"), shared, "{name}");
    }
    assert!(!bot.join("projects").exists());
}

#[cfg(unix)]
#[test]
fn a_new_account_links_where_the_existing_accounts_already_do() {
    let sandbox = Sandbox::new("account-shared-existing");
    sandbox.install_fake_as_claude();
    let earlier = sandbox.data.join("shared").join("claude").join("projects");
    let old = account_home(&sandbox, "old");
    fs::create_dir_all(&earlier).expect("earlier shared dir");
    fs::create_dir_all(&old).expect("old home");
    std::os::unix::fs::symlink(&earlier, old.join("projects")).expect("old link");
    assert_eq!(
        run(&sandbox, &["account", "add", "claude", "new"])
            .status
            .code(),
        Some(0)
    );
    assert_eq!(
        fs::canonicalize(account_home(&sandbox, "new").join("projects")).expect("link"),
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
    assert!(std::path::Path::new(home).join("projects").is_dir());
    assert!(
        text.contains(&format!(
            "default\t{}",
            sandbox.home.join(".claude").display()
        )),
        "{text}"
    );
}
