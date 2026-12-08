use harness_switch::usage::{UsageUpdate, Window};

use crate::sandbox::{Sandbox, link_or_copy, wrapper_exe};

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

#[test]
fn starts_on_the_account_with_the_most_headroom() {
    let sandbox = Sandbox::new("pick-start");
    sandbox.write_config(&["acctA", "acctB"]);
    let far = harness_switch::clock::now() + 100_000;
    sandbox
        .store()
        .update(
            &harness_switch::usage::AccountId::new("acctA"),
            UsageUpdate {
                windows: [(
                    "seven_day".to_owned(),
                    Window {
                        used: 0.9,
                        resets_at: far,
                    },
                )]
                .into(),
                blocked_until: None,
            },
            harness_switch::clock::now(),
        )
        .expect("seed usage");
    let output = sandbox
        .wrapper(&[])
        .args(["claude", "-p", "hi"])
        .output()
        .expect("run wrapper");
    assert!(String::from_utf8_lossy(&output.stdout).starts_with("acct=acctB"));
    assert!(
        sandbox
            .decision_log()
            .contains("pick account=acctB headroom=1.00")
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
fn status_lists_accounts_and_marks_the_next_one() {
    let sandbox = Sandbox::new("status");
    sandbox.write_config(&["acctA", "acctB"]);
    let now = harness_switch::clock::now();
    sandbox
        .store()
        .update(
            &harness_switch::usage::AccountId::new("acctA"),
            UsageUpdate {
                windows: [(
                    "five_hour".to_owned(),
                    Window {
                        used: 0.6,
                        resets_at: now + 5000,
                    },
                )]
                .into(),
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
            .find(|l| l.starts_with(name))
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
