use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::codex::run_app_server;
use crate::sandbox::{Host, INITIALIZE, Sandbox, line_of, user_message};

const STRACE: &str = "/usr/bin/strace";
/// Without it a wrapper outlives the strace that a failed test kills, and puts the sandbox's folder back.
const KILL_ON_EXIT: &str = "--kill-on-exit";

fn strace_works() -> bool {
    let works = Command::new(STRACE)
        .args([KILL_ON_EXIT, "-qq", "-o", "/dev/null"])
        .args(["-e", "trace=%network", "true"])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !works {
        assert!(
            std::env::var_os("CI").is_none(),
            "CI must run the strace tests: install strace on the Linux runner"
        );
        eprintln!("skipped: strace is missing or may not trace here");
    }
    works
}

fn prefix(syscalls: &str, trace: &Path) -> Vec<OsString> {
    let mut prefix: Vec<OsString> = [STRACE, KILL_ON_EXIT, "-f", "-qq", "-e"]
        .map(OsString::from)
        .to_vec();
    prefix.push(format!("trace={syscalls}").into());
    prefix.extend(["-e", "signal=none", "-o"].map(OsString::from));
    prefix.push(trace.into());
    prefix
}

fn run_passthrough(sandbox: &Sandbox, prefix: &[OsString]) {
    let status = sandbox
        .wrapper(prefix)
        .args(["claude", "-p", "hi"])
        .stdout(Stdio::null())
        .status()
        .expect("run wrapper under strace");
    assert!(status.success());
}

fn run_switch(sandbox: &Sandbox, prefix: &[OsString]) {
    switch_with(sandbox, prefix, &[]);
}

fn run_switch_with_launch_files(sandbox: &Sandbox, prefix: &[OsString]) {
    let files = ["settings.json", "tools.json"].map(|name| sandbox.root.join(name));
    for file in &files {
        fs::write(file, "{}").expect("launch file");
    }
    let [settings, tools] = files.map(OsString::from);
    switch_with(
        sandbox,
        prefix,
        &["--settings".into(), settings, "--mcp-config".into(), tools],
    );
}

fn switch_with(sandbox: &Sandbox, prefix: &[OsString], extra: &[OsString]) {
    let mut command = sandbox.wrapper(prefix);
    command.args(sandbox.stream_args()).args(extra);
    let mut host = Host::start(command);
    host.send(&line_of(INITIALIZE));
    host.send(&user_message("hi"));
    host.read_until_type("result");
    let (_, status) = host.finish();
    assert!(status.success());
}

fn run_codex_passthrough(sandbox: &Sandbox, prefix: &[OsString]) {
    let status = sandbox
        .wrapper(prefix)
        .args(["codex", "exec", "hi"])
        .stdout(Stdio::null())
        .status()
        .expect("run wrapper under strace");
    assert!(status.success());
}

fn run_codex_exec_json(sandbox: &Sandbox, prefix: &[OsString]) {
    let status = sandbox
        .wrapper(prefix)
        .args(["codex", "exec", "--json", "hi"])
        .stdout(Stdio::null())
        .status()
        .expect("run wrapper under strace");
    assert_eq!(status.code(), Some(1), "the fake CLI exits 1 on a limit");
}

fn run_codex_app_server(sandbox: &Sandbox, prefix: &[OsString]) {
    run_app_server(sandbox, prefix);
}

fn run_agy_passthrough(sandbox: &Sandbox, prefix: &[OsString]) {
    let status = sandbox
        .wrapper(prefix)
        .args(["antigravity", "-p", "hi"])
        .stdout(Stdio::null())
        .status()
        .expect("run wrapper under strace");
    assert!(status.success());
}

fn run_agy_stream_json(sandbox: &Sandbox, prefix: &[OsString]) {
    let status = sandbox
        .wrapper(prefix)
        .args(["antigravity", "-p", "hi", "--output-format", "stream-json"])
        .stdout(Stdio::null())
        .status()
        .expect("run wrapper under strace");
    assert_eq!(status.code(), Some(1), "the fake CLI exits 1 on a limit");
}

fn run_agy_acp_switch(sandbox: &Sandbox, prefix: &[OsString]) {
    let mut command = sandbox.wrapper(prefix);
    command.args(["antigravity", "acp"]);
    let mut host = Host::start(command);
    // The first prompt ends with the limit.
    for (id, method) in [
        (1, "session/load"),
        (2, "session/prompt"),
        (3, "session/prompt"),
    ] {
        host.send(&format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{{"sessionId":"5f4f5ae2-9519-40ca-add4-f76886ed463d"}}}}"#
        ));
        let answer = format!(r#""id":{id}"#);
        host.read_until("the answer", |line| line.contains(&answer));
    }
    let (lines, status) = host.finish();
    assert!(status.success());
    assert!(
        lines.iter().any(|line| line.contains("ok from acctB")),
        "{lines:#?}"
    );
}

fn run_week_check(sandbox: &Sandbox, prefix: &[OsString]) {
    let now = harness_switch::clock::now();
    crate::supervised::weekly_block(sandbox, now + 86_400, 1.0);
    let status = sandbox
        .wrapper(prefix)
        .args(["check-week", "claude"])
        .status()
        .expect("check");
    assert!(status.success());
    assert_eq!(sandbox.fake_note("acctA.checks").lines().count(), 1);
}

type Scenario = fn(&Sandbox, &[OsString]);

fn scenarios() -> [(&'static str, &'static str, Scenario); 10] {
    [
        ("passthrough", "claude", run_passthrough),
        ("switch", "claude", run_switch),
        (
            "switch-launch-files",
            "claude",
            run_switch_with_launch_files,
        ),
        ("check-week", "claude", run_week_check),
        ("codex-passthrough", "codex", run_codex_passthrough),
        ("codex-exec-json", "codex", run_codex_exec_json),
        ("codex-app-server", "codex", run_codex_app_server),
        ("agy-passthrough", "antigravity", run_agy_passthrough),
        ("agy-stream-json", "antigravity", run_agy_stream_json),
        ("agy-acp-switch", "antigravity", run_agy_acp_switch),
    ]
}

fn prepared(name: &str, cli: &'static str) -> Sandbox {
    let sandbox = Sandbox::for_cli(name, cli);
    sandbox.write_config(&["acctA", "acctB"]);
    sandbox.set_behavior("acctA", "limited");
    sandbox
}

/// strace names a call `???` when the process ends before strace can read which call a thread is about to make. The kernel
/// never runs that call.
fn never_ran(line: &str) -> bool {
    let call = line.trim_start_matches(|c: char| c.is_ascii_digit() || c == ' ');
    call.starts_with("???(") || call.starts_with("<... ??? resumed>")
}

#[test]
fn neither_the_wrapper_nor_the_cli_it_starts_opens_any_socket() {
    if !strace_works() {
        return;
    }
    for (name, cli, scenario) in scenarios() {
        let sandbox = prepared(&format!("net-{name}"), cli);
        let trace = sandbox.root.join("net.trace");
        scenario(&sandbox, &prefix("%network", &trace));
        let calls = fs::read_to_string(&trace).expect("trace file");
        assert!(
            calls.lines().all(never_ran),
            "{name}: network syscalls:\n{calls}"
        );
        assert!(!calls.contains("connect("));
    }
}

#[test]
fn only_codexs_config_and_claudes_setup_token_are_read_inside_an_account_home() {
    if !strace_works() {
        return;
    }
    for (name, cli, scenario) in scenarios() {
        let sandbox = prepared(&format!("files-{name}"), cli);
        let trace = sandbox.root.join("files.trace");
        scenario(&sandbox, &prefix("%file", &trace));
        let calls = fs::read_to_string(&trace).expect("trace file");
        assert!(
            calls.contains("hs-fake-cli"),
            "{name}: the trace should cover the CLI the wrapper starts"
        );
        for account in ["acctA", "acctB"] {
            let home = sandbox.home_of(account).display().to_string();
            let resolves_the_folder = |l: &str| l.contains(&format!("readlink(\"{home}\""));
            // Codex's config can send the account's sign-in to another address, so the wrapper has to read it.
            let is_codexs_config =
                |l: &str| cli == "codex" && l.contains(&format!("\"{home}/config.toml\""));
            let is_setup_token = |l: &str| {
                cli == "claude"
                    && l.contains(&format!("\"{home}/setup-token\", O_RDONLY"))
                    && l.contains("O_NOFOLLOW")
            };
            let touched: Vec<_> = calls
                .lines()
                .filter(|l| {
                    l.contains(&home)
                        && !resolves_the_folder(l)
                        && !is_codexs_config(l)
                        && !is_setup_token(l)
                })
                .collect();
            assert!(
                touched.is_empty(),
                "{name}: {account} touched:\n{touched:#?}"
            );
        }
    }
}
