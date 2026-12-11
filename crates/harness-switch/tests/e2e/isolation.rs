//! Runs the wrapper and the CLI it starts under strace and checks the hard rules from the outside:
//! no socket of any kind, and no path under an account home is ever touched.

use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::codex::run_app_server;
use crate::sandbox::{Host, INITIALIZE, Sandbox, line_of, user_message};

const STRACE: &str = "/usr/bin/strace";

fn strace_works() -> bool {
    let works = Command::new(STRACE)
        .args(["-qq", "-o", "/dev/null", "-e", "trace=%network", "true"])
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
    let mut prefix: Vec<OsString> = [STRACE, "-f", "-qq", "-e"].map(OsString::from).to_vec();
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
    let mut command = sandbox.wrapper(prefix);
    command.args(sandbox.stream_args());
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

/// Observed: the CLI's stdout goes through the wrapper, which records the limit and never switches.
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

/// Antigravity: the usage refresh and the home-override probe run `agy` too, before the picked account starts.
fn run_agy_passthrough(sandbox: &Sandbox, prefix: &[OsString]) {
    let status = sandbox
        .wrapper(prefix)
        .args(["antigravity", "-p", "hi"])
        .stdout(Stdio::null())
        .status()
        .expect("run wrapper under strace");
    assert!(status.success());
}

/// Switched: the limit on acctA reruns the conversation on acctB.
fn run_agy_stream_json(sandbox: &Sandbox, prefix: &[OsString]) {
    let status = sandbox
        .wrapper(prefix)
        .args(["antigravity", "-p", "hi", "--output-format", "stream-json"])
        .stdout(Stdio::null())
        .status()
        .expect("run wrapper under strace");
    assert!(status.success());
}

type Scenario = fn(&Sandbox, &[OsString]);

/// Name, the CLI the sandbox is configured for, and what to run.
fn scenarios() -> [(&'static str, &'static str, Scenario); 7] {
    [
        ("passthrough", "claude", run_passthrough),
        ("switch", "claude", run_switch),
        ("codex-passthrough", "codex", run_codex_passthrough),
        ("codex-exec-json", "codex", run_codex_exec_json),
        ("codex-app-server", "codex", run_codex_app_server),
        ("agy-passthrough", "antigravity", run_agy_passthrough),
        ("agy-stream-json", "antigravity", run_agy_stream_json),
    ]
}

fn prepared(name: &str, cli: &'static str) -> Sandbox {
    let sandbox = Sandbox::for_cli(name, cli);
    sandbox.write_config(&["acctA", "acctB"]);
    sandbox.set_behavior("acctA", "limited");
    sandbox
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
            calls.trim().is_empty(),
            "{name}: network syscalls:\n{calls}"
        );
        assert!(!calls.contains("connect("));
    }
}

#[test]
fn no_path_inside_an_account_home_is_ever_touched() {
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
            // Resolving the folder's own path (the same-folder check) reads nothing inside it.
            let resolves_the_folder = |l: &str| l.contains(&format!("readlink(\"{home}\""));
            let touched: Vec<_> = calls
                .lines()
                .filter(|l| l.contains(&home) && !resolves_the_folder(l))
                .collect();
            assert!(
                touched.is_empty(),
                "{name}: {account} touched:\n{touched:#?}"
            );
        }
    }
}
