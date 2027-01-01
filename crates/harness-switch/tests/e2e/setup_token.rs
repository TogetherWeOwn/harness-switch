use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::{Command, Output, Stdio};

use crate::sandbox::{Host, INITIALIZE, Sandbox, fake_exe, line_of, user_message};

const KEY: &str = "CLAUDE_CODE_OAUTH_TOKEN";
const START: &[&str] = &["claude", "-p", "hi"];

fn plant(sandbox: &Sandbox, account: &str) {
    let path = sandbox.home_of(account).join("setup-token");
    fs::write(&path, format!("planted-key-{account}\n")).expect("token");
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).expect("private");
}

fn wrapper(sandbox: &Sandbox) -> Command {
    let mut command = sandbox.wrapper(&[]);
    command
        .env(KEY, "planted-key-caller")
        .env("FAKE_CHECK_TOKEN", "1")
        .stderr(Stdio::piped());
    command
}

fn no_key(bytes: &[u8]) {
    assert!(!String::from_utf8_lossy(bytes).contains("planted-key-"));
}

fn check_files(dir: &Path) {
    for entry in fs::read_dir(dir).expect("sandbox") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            check_files(&path);
        } else if !path.ends_with("setup-token") {
            no_key(&fs::read(path).expect("file"));
        }
    }
}

fn run(sandbox: &Sandbox, args: &[&str]) -> Output {
    let output = wrapper(sandbox).args(args).output().expect("wrapper");
    no_key(&output.stdout);
    no_key(&output.stderr);
    check_files(&sandbox.root);
    output
}

#[test]
fn only_the_added_accounts_own_key_reaches_claude() {
    let sandbox = Sandbox::new("token");
    sandbox.write_config(&["acctA"]);
    plant(&sandbox, "acctA");
    assert!(run(&sandbox, START).status.success());
    assert_eq!(sandbox.fake_note("acctA.token"), "matched\n");
    assert_eq!(sandbox.fake_note("version.token"), "absent\n");

    let own = wrapper(&sandbox)
        .env("CLAUDE_CONFIG_DIR", sandbox.home_of("acctA"))
        .args(START)
        .output()
        .expect("own account");
    no_key(&own.stdout);
    no_key(&own.stderr);
    check_files(&sandbox.root);
    assert!(own.status.success());
    assert_eq!(sandbox.fake_note("acctA.token"), "matched\nabsent\n");

    assert!(run(&sandbox, &["claude", "--version"]).status.success());
    assert_eq!(sandbox.fake_note("version.token"), "absent\nabsent\n");
}

#[test]
fn inline_and_file_settings_leave_the_key_in_effect() {
    let sandbox = Sandbox::new("token-settings");
    sandbox.write_config(&["acctA"]);
    plant(&sandbox, "acctA");
    let settings = r#"{"env":{"claude_code_oauth_token":"wrong","ANTHROPIC_API_KEY":"wrong"}}"#;
    let file = sandbox.root.join("settings.json");
    fs::write(&file, settings).expect("settings");
    for flag in [
        format!("--settings={settings}"),
        format!("--settings={}", file.display()),
    ] {
        let output = run(&sandbox, &["claude", "-p", "hi", &flag]);
        assert!(output.status.success());
        assert!(!String::from_utf8_lossy(&output.stdout).contains("route=inherited"));
    }
    assert_eq!(sandbox.fake_note("acctA.token"), "matched\nmatched\n");
}

fn switch(second_has_token: bool) {
    let sandbox = Sandbox::new("token-switch");
    sandbox.write_config(&["acctA", "acctB"]);
    sandbox.set_behavior("acctA", "limited");
    plant(&sandbox, "acctA");
    if second_has_token {
        plant(&sandbox, "acctB");
    }
    let settings = sandbox.root.join("settings.json");
    fs::write(&settings, r#"{"env":{"CLAUDE_CODE_OAUTH_TOKEN":"wrong"}}"#).expect("settings");
    let mut command = wrapper(&sandbox);
    command
        .args(sandbox.stream_args())
        .arg("--settings")
        .arg(settings)
        .stderr(fs::File::create(sandbox.root.join("stderr")).expect("stderr"));
    let mut host = Host::start(command);
    host.send(&line_of(INITIALIZE));
    host.send(&user_message("hi"));
    host.read_until_type("result");
    // The merged settings files still exist while the session is open.
    check_files(&sandbox.state.join("private"));
    let (lines, status) = host.finish();
    assert!(status.success());
    no_key(lines.join("\n").as_bytes());
    check_files(&sandbox.root);
    assert!(lines.iter().any(|line| line.contains("ok from acctB")));
    assert_eq!(sandbox.fake_note("acctA.token"), "matched\n");
    assert_eq!(
        sandbox.fake_note("acctB.token"),
        if second_has_token {
            "matched\n"
        } else {
            "absent\n"
        }
    );
}

#[test]
fn a_move_uses_the_next_key() {
    switch(true);
}

#[test]
fn a_move_to_a_saved_sign_in_drops_the_key() {
    switch(false);
}

#[test]
fn invalid_files_refuse_only_their_own_account() {
    let sandbox = Sandbox::new("token-invalid");
    sandbox.write_config(&["acctA", "acctB"]);
    plant(&sandbox, "acctB");
    let path = sandbox.home_of("acctA").join("setup-token");
    let mut accepted = Vec::new();
    for problem in ["public", "empty", "link", "two lines"] {
        plant(&sandbox, "acctA");
        match problem {
            "public" => fs::set_permissions(&path, fs::Permissions::from_mode(0o644)),
            "empty" => fs::write(&path, ""),
            "link" => {
                fs::remove_file(&path).expect("remove");
                symlink(sandbox.home_of("acctB").join("setup-token"), &path)
            }
            _ => fs::write(&path, "planted-key-first\nplanted-key-second\n"),
        }
        .expect("invalid file");
        sandbox.prefer("acctA");
        let output = run(&sandbox, START);
        let error = String::from_utf8_lossy(&output.stderr);
        if output.status.success() || !error.contains("acctA") || !error.contains("setup-token") {
            accepted.push(problem);
        }
        sandbox.prefer("acctB");
        assert!(run(&sandbox, START).status.success());
        fs::remove_file(&path).expect("remove");
    }
    assert!(accepted.is_empty(), "{accepted:?}");
    assert!(sandbox.fake_note("acctA.token").is_empty());
    assert_eq!(sandbox.fake_note("acctB.token"), "matched\n".repeat(4));
}

#[test]
fn status_and_list_keep_keys_private_and_report_a_refusal() {
    let sandbox = Sandbox::new("token-status");
    sandbox.write_raw_config(&format!(
        "[claude]\nbinary = '{}'\ndefault_account = false\n",
        fake_exe().display()
    ));
    let account = sandbox.data.join("accounts/claude/acctA");
    fs::create_dir_all(&account).expect("account");
    fs::write(account.join("setup-token"), "planted-key-acctA").expect("token");
    fs::set_permissions(
        account.join("setup-token"),
        fs::Permissions::from_mode(0o400),
    )
    .expect("private");
    for args in [
        &["status", "claude"][..],
        &["status", "claude", "--json"],
        &["account", "list", "claude"],
    ] {
        let output = run(&sandbox, args);
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("acctA"));
    }
    sandbox.set_behavior("acctA", "revoked");
    run(
        &sandbox,
        &["claude", "-p", "hi", "--output-format", "stream-json"],
    );
    assert_eq!(sandbox.fake_note("acctA.token"), "matched\nmatched\n");
    assert!(sandbox.usage_of("acctA").signed_out_at.is_some());
    let list = run(&sandbox, &["account", "list", "claude"]);
    assert!(String::from_utf8_lossy(&list.stdout).contains("signed-out"));
}

#[test]
fn the_weekly_check_uses_the_same_key() {
    let sandbox = Sandbox::new("token-week");
    sandbox.write_config(&["acctA"]);
    plant(&sandbox, "acctA");
    crate::supervised::weekly_block(&sandbox, harness_switch::clock::now() + 86400, 1.0);
    assert!(run(&sandbox, &["check-week", "claude"]).status.success());
    assert_eq!(sandbox.fake_note("acctA.token"), "matched\n");
}

#[test]
fn shared_settings_cannot_replace_the_selected_key() {
    let sandbox = Sandbox::new("token-shared");
    sandbox.write_config(&["acctA"]);
    plant(&sandbox, "acctA");
    let config = sandbox.root.join("config-dir");
    let project = sandbox.root.join("project");
    let local = project.join(".claude");
    fs::create_dir_all(&local).unwrap();
    fs::create_dir_all(&config).unwrap();
    for (path, other) in [
        (
            config.join("settings.json"),
            "--setting-sources=project,local",
        ),
        (
            local.join("settings.local.json"),
            "--setting-sources=user,project",
        ),
        (local.join("settings.json"), "--setting-sources=user,local"),
    ] {
        fs::write(
            &path,
            r#"{"env":{"claude_code_oauth_token":"planted-key-other"}}"#,
        )
        .unwrap();
        let launch = |flags: &[&str]| {
            wrapper(&sandbox)
                .env("CLAUDE_CONFIG_DIR", &config)
                .current_dir(&project)
                .args(START)
                .args(flags)
                .output()
                .unwrap()
        };
        let output = launch(&[]);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains(KEY));
        no_key(&output.stderr);
        no_key(&output.stdout);
        assert!(launch(&["--setting-sources", ""]).status.success());
        assert!(launch(&[other]).status.success());
        assert!(!launch(&["--append-system-prompt", other]).status.success());
        assert!(!launch(&["--", "--setting-sources", ""]).status.success());
        fs::write(&path, r#"{"env":{"UNRELATED":"ok"}}"#).unwrap();
        assert!(launch(&[]).status.success());
    }
}

#[test]
fn a_project_below_home_does_not_reenable_user_settings() {
    let sandbox = Sandbox::new("token-nested");
    sandbox.write_config(&["acctA"]);
    plant(&sandbox, "acctA");
    let home = sandbox.root.join("user");
    let project = home.join("project");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir_all(home.join(".claude")).unwrap();
    fs::write(
        home.join(".claude/settings.json"),
        r#"{"env":{"CLAUDE_CODE_OAUTH_TOKEN":"wrong"}}"#,
    )
    .unwrap();
    let launch = |sources: &str| {
        wrapper(&sandbox)
            .env("HOME", &home)
            .env_remove("CLAUDE_CONFIG_DIR")
            .current_dir(&project)
            .args(START)
            .args(["--setting-sources", sources])
            .output()
            .unwrap()
    };
    assert!(launch("project,local").status.success());
    assert!(!launch("user").status.success());
    fs::create_dir(home.join(".git")).unwrap();
    assert!(launch("project,local").status.success());
}

#[test]
fn refresh_ignores_disabled_settings_even_under_a_symlinked_home() {
    let sandbox = Sandbox::new("token-refresh");
    sandbox.write_config(&["acctA", "acctB"]);
    plant(&sandbox, "acctA");
    plant(&sandbox, "acctB");
    let home = sandbox.root.join("physical");
    let alias = sandbox.root.join("alias");
    fs::create_dir_all(home.join(".claude")).unwrap();
    fs::create_dir(home.join(".git")).unwrap();
    fs::create_dir(home.join("project")).unwrap();
    symlink(&home, &alias).unwrap();
    fs::write(
        home.join(".claude/settings.json"),
        r#"{"env":{"CLAUDE_CODE_OAUTH_TOKEN":"wrong"}}"#,
    )
    .unwrap();
    let output = wrapper(&sandbox)
        .env("HOME", &alias)
        .env_remove("CLAUDE_CONFIG_DIR")
        .current_dir(home.join("project"))
        .args(START)
        .args(["--setting-sources", "project,local"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(!String::from_utf8_lossy(&output.stderr).contains(KEY));
    let explicit = wrapper(&sandbox)
        .env("HOME", &alias)
        .env_remove("CLAUDE_CONFIG_DIR")
        .current_dir(home.join("project"))
        .args(["claude", "auth", "status"])
        .output()
        .unwrap();
    assert!(!explicit.status.success());
    assert!(String::from_utf8_lossy(&explicit.stderr).contains(KEY));
}
