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
