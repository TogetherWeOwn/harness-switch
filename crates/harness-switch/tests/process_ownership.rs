//! Real-process ownership, SIGKILL death-binding, SIGCHLD=SIG_IGN, and Linux pidfd verification.
//!
//! Kept in its own integration test target so it does not touch `tests/e2e/supervised.rs` or
//! `tests/e2e/sandbox.rs`.

#![cfg(target_os = "linux")]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::ops::{Deref, DerefMut};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, kill, killpg};
use nix::unistd::Pid;

const WRAPPER: &str = env!("CARGO_BIN_EXE_harness-switch");
const FAKE_CLI: &str = env!("CARGO_BIN_EXE_hs-fake-cli");
const STRACE: &str = "/usr/bin/strace";

const INITIALIZE: &str =
    r#"{"type":"control_request","request_id":"r1","request":{"subtype":"initialize"}}"#;
const USER_MSG: &str =
    r#"{"type":"user","message":{"role":"user","content":"hi"},"session_id":""}"#;

static SEQ: AtomicUsize = AtomicUsize::new(0);

struct Scratch {
    root: PathBuf,
    home: PathBuf,
    state: PathBuf,
    data: PathBuf,
    fake: PathBuf,
    config: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Self {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("hs-proc-own-{name}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let state = root.join("state");
        let data = root.join("data");
        let fake = root.join("fake");
        for dir in [&home, &state, &data, &fake] {
            fs::create_dir_all(dir).expect("create scratch dir");
        }
        let config = root.join("config.toml");
        Self {
            root,
            home,
            state,
            data,
            fake,
            config,
        }
    }

    fn write_config_with_binary(&self, cli: &str, binary: &Path, accounts: &[&str]) {
        let mut homes = Vec::new();
        for name in accounts {
            let dir = self.root.join("homes").join(name);
            fs::create_dir_all(&dir).expect("create account dir");
            homes.push(format!("\"{}\"", dir.display()));
        }
        let body = format!(
            "[{cli}]\nbinary = \"{}\"\nhomes = [{}]\nstrategy = \"fill-first\"\nprime_idle_windows = false\n",
            binary.display(),
            homes.join(", ")
        );
        fs::write(&self.config, body).expect("write config");
    }

    fn write_config(&self, cli: &str, accounts: &[&str]) {
        self.write_config_with_binary(cli, Path::new(FAKE_CLI), accounts);
    }

    fn write_stub_cli(&self, name: &str, body: &str) -> PathBuf {
        let path = self.root.join(name);
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"2.1.144 (Claude Code)\"; exit 0; fi\n\
             for arg in \"$@\"; do if [ \"$arg\" = \"status\" ]; then echo '{{\"loggedIn\":true}}'; exit 0; fi; done\n\
             {body}\n"
        );
        install_script(&path, &script);
        path
    }

    fn set_behavior(&self, account: &str, behavior: &str) {
        fs::write(self.fake.join(format!("{account}.behavior")), behavior).expect("behavior");
    }

    /// Makes `check-week` launch its check CLI for `account`.
    fn seed_weekly_block(&self, account: &str) {
        let now = harness_switch::clock::now();
        let future = now + 86_400;
        let store = harness_switch::store::Store::new(&self.state, "claude");
        let file = store.file(&harness_switch::usage::AccountId::new(account));
        fs::create_dir_all(file.parent().expect("state dir")).expect("create state dir");
        fs::write(
            file,
            format!(
                r#"{{"windows":{{"seven_day":{{"used":1.0,"resets_at":{future}}}}},"blocked_until":{future},"updated_at":{}}}"#,
                now - 60
            ),
        )
        .expect("seed weekly block");
    }

    fn wrapper_cmd(&self, prefix: &[&str]) -> Command {
        let mut cmd = if let Some((program, rest)) = prefix.split_first() {
            let mut c = Command::new(program);
            c.args(rest).arg(WRAPPER);
            c
        } else {
            Command::new(WRAPPER)
        };
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &self.home)
            // A killed `check-week` leaves its folder there.
            .env("TMPDIR", &self.root)
            .env("FAKE_DIR", &self.fake)
            .env("HARNESS_SWITCH_CONFIG", &self.config)
            .env("HARNESS_SWITCH_STATE_DIR", &self.state)
            .env("HARNESS_SWITCH_DATA_DIR", &self.data);
        cmd
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// A start that ends with its test, also when that panics. `strace` lets the wrapper go when it is killed itself, so a
/// traced start needs a process group of its own, which ends as a whole.
struct Running(Child);

impl Deref for Running {
    type Target = Child;

    fn deref(&self) -> &Child {
        &self.0
    }
}

impl DerefMut for Running {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        // Once it has been waited for, its number can belong to another process.
        if !matches!(self.0.try_wait(), Ok(None)) {
            return;
        }
        let group = Pid::from_raw(i32::try_from(self.0.id()).expect("pid fits i32"));
        let _ = killpg(group, Signal::SIGKILL);
        kill_and_reap(&mut self.0);
        // Nobody waits for the others in the group, and the folder goes next.
        let deadline = Instant::now() + Duration::from_secs(2);
        while killpg(group, None).is_ok() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// The test process never opens the started file for writing. A child that a parallel test forks holds an open file until
/// it starts its own program, and Linux refuses to start a file open for writing with "text file busy".
fn install_script(path: &Path, script: &str) {
    let draft = path.with_added_extension("draft");
    fs::write(&draft, script).expect("write script draft");
    let installed = Command::new("install")
        .args(["-m", "755"])
        .args([draft.as_path(), path])
        .status();
    assert!(installed.expect("run install").success(), "install script");
}

fn direct_children(parent_pid: u32) -> Vec<(u32, String)> {
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return found;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some((left, right)) = stat.rsplit_once(')') else {
            continue;
        };
        let Some((_, comm)) = left.split_once('(') else {
            continue;
        };
        let mut fields = right.split_whitespace();
        let _state = fields.next();
        let ppid = fields.next().and_then(|s| s.parse::<u32>().ok());
        if ppid == Some(parent_pid) {
            found.push((pid, comm.to_owned()));
        }
    }
    found
}

fn wait_for_child(parent_pid: u32, name: &str, timeout: Duration) -> Option<u32> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        for (pid, comm) in direct_children(parent_pid) {
            if comm == name {
                return Some(pid);
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    None
}

fn process_alive(pid: u32) -> bool {
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some((_, right)) = stat.rsplit_once(')') else {
        return false;
    };
    !matches!(right.split_whitespace().next(), Some("Z" | "X"))
}

fn wait_gone(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !process_alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    !process_alive(pid)
}

fn send_sig(pid: u32, sig: Signal) {
    let raw = i32::try_from(pid).expect("pid fits i32");
    let _ = kill(Pid::from_raw(raw), sig);
}

fn read_line_matching(reader: &mut BufReader<impl std::io::Read>, needle: &str) -> String {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).expect("read stdout line");
        assert!(n > 0, "EOF before seeing `{needle}`");
        if line.contains(needle) {
            return line;
        }
    }
}

fn kill_and_reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn a_test_that_panics_after_a_start_leaves_no_process_and_no_folder() {
    let trace = [STRACE, "-f", "-qq", "-o", "/dev/null", "-e", "trace=prctl"];
    let strace_ok = Command::new(STRACE)
        .args(&trace[1..])
        .arg("true")
        .status()
        .is_ok_and(|status| status.success());
    for traced in [false, true] {
        if traced && !strace_ok {
            continue;
        }
        let (mut root, mut pids) = (PathBuf::new(), Vec::new());
        let test = std::panic::AssertUnwindSafe(|| {
            let scratch = Scratch::new("panics");
            root.clone_from(&scratch.root);
            let pid_file = scratch.root.join("cli.pid");
            let hold = scratch.write_stub_cli(
                "stub-hold.sh",
                &format!("echo $$ > \"{}\"; exec sleep 60", pid_file.display()),
            );
            scratch.write_config_with_binary("claude", &hold, &["acctA"]);
            let mut command = scratch.wrapper_cmd(if traced { &trace } else { &[] });
            if traced {
                command.process_group(0);
            }
            let child = command
                .args(["claude", "-p", "hi", "--output-format", "stream-json"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .spawn()
                .map(Running)
                .expect("spawn wrapper");
            pids.push(child.id());
            pids.extend(wait_for_pid_file(&pid_file, Duration::from_secs(5)));
            if traced {
                let wrapper = wait_for_child(child.id(), "harness-switch", Duration::from_secs(3));
                pids.extend(wrapper);
            }
            std::panic::resume_unwind(Box::new("the test failed"));
        });
        assert!(std::panic::catch_unwind(test).is_err());
        assert_eq!(pids.len(), 2 + usize::from(traced), "traced: {traced}");
        for pid in pids {
            let gone = wait_gone(pid, Duration::from_secs(2));
            if !gone {
                send_sig(pid, Signal::SIGKILL);
            }
            assert!(gone, "traced: {traced}: {pid} is left");
        }
        assert!(!root.exists(), "traced: {traced}: the folder is left");
    }
}

/// Switched sessions (`supervise.rs`) bind their CLI to the wrapper via `PR_SET_PDEATHSIG(SIGKILL)`.
/// A CLI busy in a turn (not reading stdin, so stdin EOF does not stop it) must die when the
/// wrapper receives `SIGKILL`.
#[test]
fn sigkill_to_switched_wrapper_leaves_no_orphaned_cli() {
    let scratch = Scratch::new("switched-sigkill");
    let pid_file = scratch.root.join("switched.pid");
    let busy_cli = scratch.write_stub_cli(
        "stub-switched-busy.sh",
        &format!(
            "echo $$ > \"{}\"\n\
             read -r _init\n\
             printf '%s\\n' '{{\"type\":\"control_response\",\"response\":{{\"subtype\":\"success\",\"request_id\":\"r1\"}}}}'\n\
             exec sleep 60",
            pid_file.display()
        ),
    );
    scratch.write_config_with_binary("claude", &busy_cli, &["acctA", "acctB"]);

    for round in 0..12 {
        let _ = fs::remove_file(&pid_file);
        let mut child = scratch
            .wrapper_cmd(&[])
            .args([
                "claude",
                "-p",
                "--verbose",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map(Running)
            .expect("spawn wrapper");

        let mut stdin = child.stdin.take().expect("stdin");
        let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));
        writeln!(stdin, "{INITIALIZE}").expect("send init");
        stdin.flush().expect("flush init");
        read_line_matching(&mut stdout, "control_response");

        let cli_pid = wait_for_pid_file(&pid_file, Duration::from_secs(3))
            .expect("switched CLI should record its PID");
        assert!(process_alive(cli_pid));

        // Vary timing slightly before SIGKILL.
        std::thread::sleep(Duration::from_millis((round % 4) * 15));
        kill_and_reap(&mut child);

        let died = wait_gone(cli_pid, Duration::from_secs(2));
        if !died {
            send_sig(cli_pid, Signal::SIGKILL);
        }
        assert!(
            died,
            "round {round}: switched CLI {cli_pid} outlived SIGKILLed wrapper"
        );
    }
}

/// Foreground waiting passthrough (holding a private `--settings` file) binds the CLI to the
/// wrapper on Linux and preserves the CLI's exit status even when the caller ignores `SIGCHLD`.
#[test]
fn foreground_passthrough_survives_sigchld_ign_and_dies_with_sigkill() {
    let scratch = Scratch::new("fg-passthrough");
    let settings = scratch.root.join("settings.json");
    fs::write(&settings, r#"{"fastMode":true}"#).expect("write settings");

    // 1. Under SIGCHLD=SIG_IGN, exit code 3 is preserved (not auto-reaped into 1).
    let exit3 = scratch.write_stub_cli("stub-exit3.sh", "exit 3");
    scratch.write_config_with_binary("claude", &exit3, &["acctA"]);
    for round in 0..5 {
        let status = scratch
            .wrapper_cmd(&["/usr/bin/env", "--ignore-signal=CHLD"])
            .args(["claude", "-p", "hi", "--settings"])
            .arg(&settings)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("run foreground passthrough");
        assert_eq!(
            status.code(),
            Some(3),
            "round {round}: foreground passthrough lost exit code under SIGCHLD=SIG_IGN"
        );
    }

    // 2. SIGKILL to the waiting wrapper kills the CLI too.
    let pid_file = scratch.root.join("fg.pid");
    let hold = scratch.write_stub_cli(
        "stub-fg-hold.sh",
        &format!("echo $$ > \"{}\"; exec sleep 60", pid_file.display()),
    );
    scratch.write_config_with_binary("claude", &hold, &["acctA"]);
    for round in 0..5 {
        let _ = fs::remove_file(&pid_file);
        let mut child = scratch
            .wrapper_cmd(&[])
            .args(["claude", "-p", "hi", "--settings"])
            .arg(&settings)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(Running)
            .expect("spawn foreground passthrough");

        let cli_pid = wait_for_pid_file(&pid_file, Duration::from_secs(3))
            .expect("foreground CLI should record its PID");
        assert!(process_alive(cli_pid));
        kill_and_reap(&mut child);

        assert!(
            wait_gone(cli_pid, Duration::from_secs(2)),
            "round {round}: foreground CLI {cli_pid} outlived SIGKILLed wrapper"
        );
    }
}

/// A start that the wrapper waits for differs from one that it replaces itself with only in who has the pid.
#[test]
fn a_waiting_wrapper_starts_the_cli_with_the_signals_of_a_bare_start() {
    let scratch = Scratch::new("fg-signals");
    let settings = scratch.root.join("settings.json");
    fs::write(&settings, r#"{"fastMode":true}"#).expect("write settings");
    let stub = scratch.write_stub_cli(
        "stub-fg-signals.sh",
        "exec grep -E '^Sig(Blk|Ign)' /proc/self/status",
    );
    scratch.write_config_with_binary("claude", &stub, &["acctA"]);
    let signals = |more: &[&Path]| {
        let mut run = scratch.wrapper_cmd(&["/usr/bin/env", "--ignore-signal=HUP"]);
        run.args(["claude", "-p", "hi"]).args(more);
        let output = run.stdin(Stdio::null()).output().expect("run");
        assert!(output.status.success());
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let bare = signals(&[]);
    assert_eq!(bare.lines().count(), 2, "{bare}");
    assert_eq!(signals(&[Path::new("--settings"), &settings]), bare);
}

/// Ctrl-C can come while the CLI's process still binds itself to the wrapper.
#[test]
fn a_signal_right_before_the_cli_runs_ends_a_waiting_wrapper_the_same_way() {
    use std::os::unix::process::ExitStatusExt;
    let scratch = Scratch::new("fg-early-signal");
    let settings = scratch.root.join("settings.json");
    fs::write(&settings, r#"{"fastMode":true}"#).expect("write settings");
    let ran = scratch.root.join("ran");
    let stub = scratch.write_stub_cli("stub-fg-ran.sh", &format!("touch '{}'", ran.display()));
    scratch.write_config_with_binary("claude", &stub, &["acctA"]);
    let hold = [STRACE, "-f", "-qq", "-o", "/dev/null", "-e", "trace=prctl"];
    let hold = [&hold[..], &["-e", "inject=prctl:delay_enter=700000"]].concat();
    let holds = Command::new(STRACE).args(&hold[1..]).arg("true").status();
    if !holds.is_ok_and(|status| status.success()) {
        return;
    }
    let mut run = scratch.wrapper_cmd(&hold);
    run.args(["claude", "-p", "hi", "--settings"])
        .arg(&settings);
    run.stdin(Stdio::null()).stderr(Stdio::piped());
    let mut child = Running(run.process_group(0).spawn().expect("spawn"));
    let starts = |entry: fs::DirEntry| {
        let args = fs::read(entry.path().join("cmdline")).unwrap_or_default();
        let args = String::from_utf8_lossy(&args).into_owned();
        args.contains("\0__become\0")
            && args.contains("\0-p\0")
            && args.contains(&*stub.to_string_lossy())
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while !fs::read_dir("/proc").expect("proc").flatten().any(&starts) {
        assert!(Instant::now() < deadline, "the CLI's process never came");
        std::thread::sleep(Duration::from_millis(10));
    }
    let group = Pid::from_raw(i32::try_from(child.id()).expect("pid"));
    nix::sys::signal::killpg(group, Signal::SIGINT).expect("signal");
    let stderr = std::io::read_to_string(child.stderr.take().expect("stderr")).expect("stderr");
    let status = child.wait().expect("wait");
    assert_eq!(status.signal(), Some(2), "{stderr}");
    assert!(!stderr.contains("cannot start"), "{stderr}");
    assert!(!ran.exists());
}

/// `check-week claude` binds its isolated check CLI to the wrapper via `PR_SET_PDEATHSIG(SIGKILL)`.
#[test]
fn sigkill_to_check_week_leaves_no_orphaned_cli() {
    let scratch = Scratch::new("check-week-sigkill");
    let pid_file = scratch.root.join("week.pid");
    let hold = scratch.write_stub_cli(
        "stub-week-hold.sh",
        &format!("echo $$ > \"{}\"; exec sleep 60", pid_file.display()),
    );
    scratch.write_config_with_binary("claude", &hold, &["acctA"]);
    scratch.seed_weekly_block("acctA");

    for round in 0..5 {
        let _ = fs::remove_file(&pid_file);
        let mut child = scratch
            .wrapper_cmd(&[])
            .args(["check-week", "claude"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(Running)
            .expect("spawn check-week");

        let cli_pid = wait_for_pid_file(&pid_file, Duration::from_secs(5))
            .expect("check-week CLI should start");
        assert!(process_alive(cli_pid));
        kill_and_reap(&mut child);

        assert!(
            wait_gone(cli_pid, Duration::from_secs(2)),
            "round {round}: check-week CLI {cli_pid} outlived SIGKILLed wrapper"
        );
    }
}

/// Under `strace`, verify that Linux `harness-switch` uses `pidfd_open` + `pidfd_send_signal`
/// (never raw `kill(child_pid, ...)`) and arms `PR_SET_PDEATHSIG(SIGKILL)` across switched
/// handoff and signal forwarding.
#[test]
fn linux_wrapper_signals_only_via_pidfd_and_arms_pdeathsig() {
    let strace_ok = Command::new(STRACE)
        .args(["-qq", "-o", "/dev/null", "-e", "trace=pidfd_open", "true"])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !strace_ok {
        return;
    }

    let scratch = Scratch::new("strace-pidfd");
    scratch.write_config("claude", &["acctA", "acctB"]);
    scratch.set_behavior("acctA", "limited");
    scratch.set_behavior("acctB", "ok");

    let trace = scratch.root.join("syscalls.trace");
    let trace_arg = trace.display().to_string();
    let prefix = [
        STRACE,
        "-f",
        "-qq",
        "-e",
        "trace=pidfd_open,pidfd_send_signal,kill,prctl",
        "-o",
        &trace_arg,
    ];
    let mut child = scratch
        .wrapper_cmd(&prefix)
        .process_group(0)
        .args([
            "claude",
            "-p",
            "--verbose",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map(Running)
        .expect("spawn traced switched session");

    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));
    writeln!(stdin, "{INITIALIZE}").expect("init");
    writeln!(stdin, "{USER_MSG}").expect("prompt");
    stdin.flush().expect("flush");
    // Triggers account switch (terminating acctA CLI via pidfd_send_signal) and succeeds on acctB.
    read_line_matching(&mut stdout, "ok from acctB");

    // Keep stdin open so acctB stays alive until SignalForwarder delivers SIGTERM via pidfd.
    let wrapper_pid = wait_for_child(child.id(), "harness-switch", Duration::from_secs(3))
        .expect("traced harness-switch process");
    send_sig(wrapper_pid, Signal::SIGTERM);
    let status = child.wait().expect("wait for traced wrapper");
    drop(stdin);
    assert!(
        status.code() == Some(143) || !status.success(),
        "expected SIGTERM exit after forwarding, got {status:?}"
    );

    let log = fs::read_to_string(&trace).expect("read strace log");
    let pidfd_opens = log.lines().filter(|l| l.contains("pidfd_open(")).count();
    let pidfd_sends = log
        .lines()
        .filter(|l| l.contains("pidfd_send_signal("))
        .count();
    let pdeathsig_arms = log
        .lines()
        .filter(|l| l.contains("PR_SET_PDEATHSIG"))
        .count();
    let raw_kills: Vec<&str> = log.lines().filter(|l| l.contains(" kill(")).collect();

    let pidfd_enosys = log
        .lines()
        .any(|l| l.contains("pidfd_open(") && l.contains("= -1 ENOSYS"));

    assert!(
        pidfd_opens >= 2,
        "expected pidfd_open attempts for both switched CLIs, got {pidfd_opens}:\n{log}"
    );
    assert!(
        pdeathsig_arms >= 2,
        "expected PR_SET_PDEATHSIG for switched CLIs, got {pdeathsig_arms}:\n{log}"
    );
    if !pidfd_enosys {
        assert!(
            pidfd_sends >= 2,
            "expected pidfd_send_signal for switch terminate and SIGTERM forward, got {pidfd_sends}:\n{log}"
        );
        assert!(
            raw_kills.is_empty(),
            "wrapper must not call raw kill(2) when pidfd_open succeeds:\n{raw_kills:#?}"
        );
    } else {
        assert!(
            raw_kills.len() >= 2,
            "expected locked-PID fallback kill(2) calls when pidfd_open returns ENOSYS:\n{log}"
        );
    }
}

/// Under `strace` fault injection (`pidfd_open -> ENOSYS`), verify the supported locked-PID
/// fallback still switches accounts, forwards `SIGTERM`, arms `PR_SET_PDEATHSIG`, and leaves no
/// orphaned CLI.
#[test]
fn linux_pidfd_enosys_fallback_switches_and_forwards_cleanly() {
    let inject_ok = Command::new(STRACE)
        .args([
            "-qq",
            "-o",
            "/dev/null",
            "-e",
            "inject=pidfd_open:error=ENOSYS",
            "true",
        ])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !inject_ok {
        return;
    }

    let scratch = Scratch::new("strace-pidfd-enosys");
    scratch.write_config("claude", &["acctA", "acctB"]);
    scratch.set_behavior("acctA", "limited");
    scratch.set_behavior("acctB", "ok");

    let trace = scratch.root.join("enosys.trace");
    let trace_arg = trace.display().to_string();
    let prefix = [
        STRACE,
        "-f",
        "-qq",
        "-e",
        "trace=pidfd_open,pidfd_send_signal,kill,prctl",
        "-e",
        "inject=pidfd_open:error=ENOSYS",
        "-o",
        &trace_arg,
    ];
    let mut child = scratch
        .wrapper_cmd(&prefix)
        .process_group(0)
        .args([
            "claude",
            "-p",
            "--verbose",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map(Running)
        .expect("spawn ENOSYS traced switched session");

    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));
    writeln!(stdin, "{INITIALIZE}").expect("init");
    writeln!(stdin, "{USER_MSG}").expect("prompt");
    stdin.flush().expect("flush");
    read_line_matching(&mut stdout, "ok from acctB");

    let wrapper_pid = wait_for_child(child.id(), "harness-switch", Duration::from_secs(3))
        .expect("traced harness-switch process");
    send_sig(wrapper_pid, Signal::SIGTERM);
    let status = child.wait().expect("wait for ENOSYS traced wrapper");
    drop(stdin);
    assert!(
        status.code() == Some(143) || !status.success(),
        "expected SIGTERM exit under ENOSYS fallback, got {status:?}"
    );

    let log = fs::read_to_string(&trace).expect("read ENOSYS trace log");
    let enosys_hits = log
        .lines()
        .filter(|l| l.contains("pidfd_open(") && l.contains("ENOSYS"))
        .count();
    let pdeathsig_arms = log
        .lines()
        .filter(|l| l.contains("PR_SET_PDEATHSIG"))
        .count();
    let raw_kills = log.lines().filter(|l| l.contains(" kill(")).count();

    assert!(
        enosys_hits >= 2,
        "expected injected ENOSYS on pidfd_open:\n{log}"
    );
    assert!(
        pdeathsig_arms >= 2,
        "expected PR_SET_PDEATHSIG under ENOSYS fallback:\n{log}"
    );
    assert!(
        raw_kills >= 2,
        "expected locked-PID fallback kill(2) under ENOSYS:\n{log}"
    );
}

/// Under `strace` fault injection (`/proc/self/fd/N -> EMFILE`), verify that a failed exec-status
/// pipe reopen in Linux `__become` is reported as a failed start rather than empty output or exit
/// 127. glibc opens files with `openat` and musl with `open`, which some architectures lack (`?`).
#[test]
fn linux_status_pipe_reopen_emfile_is_reported_as_failed_start() {
    let inject_ok = Command::new(STRACE)
        .args([
            "-qq",
            "-o",
            "/dev/null",
            "-e",
            "trace=?open,openat",
            "-e",
            "inject=?open,openat:error=EMFILE:when=1",
            "true",
        ])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !inject_ok {
        return;
    }

    let scratch = Scratch::new("strace-pipe-emfile");
    let trace = scratch.root.join("emfile.trace");
    let mut cmd = Command::new(STRACE);
    cmd.args([
        "-f",
        "-qq",
        "-e",
        "trace=?open,openat",
        "-e",
        "inject=?open,openat:error=EMFILE",
        "-o",
    ])
    .arg(&trace);
    for fd in 3..=12 {
        cmd.arg("-P").arg(format!("/proc/self/fd/{fd}"));
    }
    cmd.arg(WRAPPER)
        .args(["account", "add", "claude", "work"])
        .env_clear()
        .env("HOME", &scratch.home)
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null());
    let output = cmd.output().expect("run strace EMFILE fault injection");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let log = fs::read_to_string(&trace).expect("read emfile trace");
    assert!(
        log.contains("EMFILE") && log.contains("INJECTED"),
        "expected EMFILE injection on /proc/self/fd/N:\n{log}\nstderr:\n{stderr}"
    );
    assert_eq!(output.status.code(), Some(1), "stderr:\n{stderr}");
    assert!(
        stderr.contains("claude --version did not answer"),
        "reopen EMFILE must report failed start, not version error:\n{stderr}"
    );
    assert!(
        !stderr.contains("added accounts need Claude Code"),
        "reopen EMFILE misdiagnosed as outdated CLI:\n{stderr}"
    );
}

fn wait_for_pid_file(path: &Path, timeout: Duration) -> Option<u32> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            return Some(pid);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    None
}

/// Verify observed runs under `SIGCHLD = SIG_IGN` forward `SIGTERM` cleanly to live CLIs and
/// leave zero orphaned processes on `SIGKILL`.
#[test]
fn observed_runs_under_sigchld_ign_forward_and_die_cleanly() {
    let scratch = Scratch::new("observed-stress");
    let pid_file = scratch.root.join("obs.pid");
    let hold = scratch.write_stub_cli(
        "stub-obs-hold.sh",
        &format!("echo $$ > \"{}\"; exec sleep 60", pid_file.display()),
    );
    scratch.write_config_with_binary("claude", &hold, &["acctA"]);

    for round in 0..8 {
        let _ = fs::remove_file(&pid_file);
        let mut child = scratch
            .wrapper_cmd(&["/usr/bin/env", "--ignore-signal=CHLD"])
            .args(["claude", "-p", "hi", "--output-format", "stream-json"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map(Running)
            .expect("spawn observed wrapper");

        let cli_pid = wait_for_pid_file(&pid_file, Duration::from_secs(3))
            .expect("observed CLI should record its PID");
        assert!(process_alive(cli_pid));

        if round % 2 == 0 {
            send_sig(child.id(), Signal::SIGTERM);
            let _ = child.wait();
        } else {
            kill_and_reap(&mut child);
        }

        assert!(
            wait_gone(cli_pid, Duration::from_secs(2)),
            "round {round}: observed CLI {cli_pid} survived wrapper end"
        );
    }
}

/// Verify that Linux `__become` leaks no extra pipe file descriptors into the exec'd CLI and that
/// parallel child spawns (`status` refreshing multiple accounts at once) do not block each other.
#[test]
fn linux_become_leaks_no_extra_fds_and_parallel_spawns_do_not_hang() {
    fn read_sorted_fds(path: &Path) -> Vec<u32> {
        let mut fds: Vec<u32> = fs::read_to_string(path)
            .expect("read recorded fds")
            .split_whitespace()
            .filter_map(|s| s.parse().ok())
            .collect();
        fds.sort_unstable();
        fds
    }

    let scratch = Scratch::new("fd-and-parallel");
    let fd_dir = scratch.root.join("fds");
    fs::create_dir_all(&fd_dir).expect("create fd record dir");
    let probe = scratch.root.join("stub-fd-probe.sh");
    let script = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = \"--version\" ]; then echo \"2.1.144 (Claude Code)\"; exit 0; fi\n\
         ls /proc/$$/fd > \"{}/$$.txt\"\n\
         sleep 0.2\n\
         echo '{{\"loggedIn\":true}}'\n",
        fd_dir.display()
    );
    install_script(&probe, &script);

    // Measure the baseline fds seen by a direct spawn of the same shell script (accounts for
    // `/bin/sh`'s own script/redirection fds such as dash's 10/11 and any runner-inherited fds).
    let direct = Command::new(&probe)
        .stdin(Stdio::null())
        .output()
        .expect("run direct fd baseline");
    assert!(direct.status.success(), "direct probe failed");
    let baseline_files: Vec<PathBuf> = fs::read_dir(&fd_dir)
        .expect("read fd dir")
        .filter_map(|e| Some(e.ok()?.path()))
        .collect();
    assert_eq!(baseline_files.len(), 1, "expected one baseline record");
    let baseline = read_sorted_fds(&baseline_files[0]);
    fs::remove_file(&baseline_files[0]).expect("remove baseline record");

    scratch.write_config_with_binary("claude", &probe, &["acctA", "acctB", "acctC", "acctD"]);

    let output = scratch
        .wrapper_cmd(&[])
        .args(["status", "claude"])
        .stdin(Stdio::null())
        .output()
        .expect("run parallel status refresh");
    assert!(
        output.status.success(),
        "status failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let records: Vec<PathBuf> = fs::read_dir(&fd_dir)
        .expect("read wrapped fd dir")
        .filter_map(|e| Some(e.ok()?.path()))
        .collect();
    assert_eq!(
        records.len(),
        4,
        "expected all four parallel accounts to run the probe"
    );
    for record in records {
        let fds = read_sorted_fds(&record);
        assert_eq!(
            fds, baseline,
            "unexpected inherited fds leaked into CLI (baseline {baseline:?}, got {fds:?})"
        );
    }
}

/// Send `SIGTERM` to a switched wrapper right around the `acctA -> acctB` replacement window and
/// verify the wrapper exits cleanly and leaves neither the old nor the new CLI running.
#[test]
fn switched_sigterm_during_replacement_reaches_new_cli() {
    let scratch = Scratch::new("switch-term");
    let pid_b = scratch.root.join("acctB.pid");
    let stub = scratch.write_stub_cli(
        "stub-switch-term.sh",
        &format!(
            "acct=$(basename \"$CLAUDE_SECURESTORAGE_CONFIG_DIR\")\n\
             if [ \"$acct\" = \"acctA\" ]; then\n\
               read -r _\n\
               echo '{{\"type\":\"control_response\",\"response\":{{\"subtype\":\"success\",\"request_id\":\"r1\"}}}}'\n\
               read -r _\n\
               echo '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"11111111-2222-3333-4444-555555555555\"}}'\n\
               echo '{{\"type\":\"assistant\",\"api_error\":\"usage_limit_reached\",\"session_id\":\"11111111-2222-3333-4444-555555555555\"}}'\n\
               exec sleep 60\n\
             else\n\
               echo $$ > \"{}\"\n\
               read -r _\n\
               echo '{{\"type\":\"control_response\",\"response\":{{\"subtype\":\"success\",\"request_id\":\"r1\"}}}}'\n\
               exec sleep 60\n\
             fi",
            pid_b.display()
        ),
    );
    scratch.write_config_with_binary("claude", &stub, &["acctA", "acctB"]);

    for round in 0..6 {
        let _ = fs::remove_file(&pid_b);
        let mut child = scratch
            .wrapper_cmd(&[])
            .args([
                "claude",
                "-p",
                "--verbose",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map(Running)
            .expect("spawn switched wrapper");

        let mut stdin = child.stdin.take().expect("stdin");
        let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));
        writeln!(stdin, "{INITIALIZE}").expect("init");
        writeln!(stdin, "{USER_MSG}").expect("prompt");
        stdin.flush().expect("flush");
        read_line_matching(&mut stdout, "control_response");

        let cli_b_pid = wait_for_pid_file(&pid_b, Duration::from_secs(5))
            .expect("replacement CLI acctB should start");
        assert!(process_alive(cli_b_pid));

        // Deliver SIGTERM right as acctB replaces acctA (staggered 0..25ms).
        if round > 0 {
            std::thread::sleep(Duration::from_millis((round * 5) as u64));
        }
        send_sig(child.id(), Signal::SIGTERM);

        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = child.try_wait().expect("poll wrapper") {
                break Some(status);
            }
            if Instant::now() >= deadline {
                kill_and_reap(&mut child);
                break None;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        drop(stdin);
        let status = status.expect("round timed out: replacement CLI missed SIGTERM");
        assert!(
            status.code() == Some(143) || !status.success(),
            "round {round}: expected SIGTERM exit, got {status:?}"
        );
        assert!(
            wait_gone(cli_b_pid, Duration::from_secs(2)),
            "round {round}: replacement CLI {cli_b_pid} survived SIGTERM"
        );
    }
}

/// A CLI gets the default `SIGPIPE`, whatever the wrapper or its caller does with it. A shell script
/// that starts with it ignored cannot reset it, so `yes | head -1` reports a broken pipe.
#[test]
fn every_start_gives_the_cli_the_default_sigpipe() {
    const STREAM: &[&str] = &[
        "claude",
        "-p",
        "--verbose",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
    ];
    let starts: &[(&str, &[&str], i32)] = &[
        ("account add", &["account", "add", "claude", "work"], 7),
        ("waiting passthrough", &["claude", "-p", "hi"], 7),
        ("switched", STREAM, 7),
        ("check-week", &["check-week", "claude"], 0),
    ];
    for (label, args, exit) in starts {
        for caller in ["--default-signal=PIPE", "--ignore-signal=PIPE"] {
            let scratch = Scratch::new("sigpipe");
            let seen = scratch.root.join("seen");
            let cli = scratch.write_stub_cli(
                "stub-sigpipe.sh",
                &format!(
                    "{{ yes | head -1 >/dev/null; echo done; }} >\"{}\" 2>&1\nexit 7",
                    seen.display()
                ),
            );
            scratch.write_config_with_binary("claude", &cli, &["acctA", "acctB"]);
            scratch.seed_weekly_block("acctA");
            let mut cmd = scratch.wrapper_cmd(&["/usr/bin/env", caller]);
            cmd.args(*args).stdin(Stdio::null());
            if *label == "waiting passthrough" {
                let settings = scratch.root.join("settings.json");
                fs::write(&settings, r#"{"fastMode":true}"#).expect("write settings");
                cmd.arg("--settings").arg(settings);
            }
            let output = cmd.output().expect("run wrapper");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                output.status.code(),
                Some(*exit),
                "{label} {caller}: {stderr}"
            );
            assert_eq!(
                fs::read_to_string(&seen).expect("the CLI should run"),
                "done\n",
                "{label} {caller}"
            );
        }
    }
}

/// Folders for a `PATH` lookup, each with a `codex` that says where it ran: `good` exits 42 and
/// `cwd`, the wrapper's current folder, exits 43.
fn path_scratch(name: &str) -> Scratch {
    let scratch = Scratch::new(name);
    for (dir, exit) in [("good", 42), ("cwd", 43)] {
        fs::create_dir_all(scratch.root.join(dir)).expect("create PATH folder");
        scratch.write_stub_cli(&format!("{dir}/codex"), &format!("echo {dir}; exit {exit}"));
    }
    scratch
}

fn add_codex(scratch: &Scratch, prefix: &[&str], path: Option<&str>) -> (Option<i32>, String) {
    let mut cmd = scratch.wrapper_cmd(prefix);
    match path {
        Some(path) => cmd.env("PATH", path),
        None => cmd.env_remove("PATH"),
    };
    let output = cmd
        .args(["account", "add", "codex", "work"])
        .current_dir(scratch.root.join("cwd"))
        .stdin(Stdio::null())
        .output()
        .expect("run account add");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    (output.status.code(), text)
}

#[test]
fn path_lookup_tells_unset_empty_and_partly_empty_apart() {
    let scratch = path_scratch("path-empty");
    let none = scratch.root.join("none").display().to_string();
    for path in [
        String::new(),
        format!(":{none}"),
        format!("{none}::{none}"),
        format!("{none}:"),
    ] {
        let (code, text) = add_codex(&scratch, &[], Some(&path));
        assert_eq!(
            code,
            Some(43),
            "PATH={path:?} is the current folder: {text}"
        );
    }

    // A name that no system folder holds, so that no installed CLI can start.
    scratch.write_stub_cli("cwd/hs-fixture-cli", "exit 43");
    fs::write(&scratch.config, "[codex]\nbinary = \"hs-fixture-cli\"\n").expect("write config");
    let (code, text) = add_codex(&scratch, &[], None);
    assert_eq!(
        code,
        Some(1),
        "an unset PATH is not the current folder: {text}"
    );
    assert!(text.contains("No such file or directory"), "{text}");
}

#[test]
fn path_lookup_goes_past_an_oversized_entry_without_trying_the_current_folder() {
    let scratch = path_scratch("path-oversized");
    let good = scratch.root.join("good").display().to_string();
    let none = scratch.root.join("none").display().to_string();
    let long_path = format!("/{}", "x/".repeat(2100));
    // One byte more than the system takes once `/codex` and the closing NUL are added.
    let just_too_long = format!("/{}yyy", "x/".repeat(2043));
    assert_eq!(just_too_long.len() + "/codex\0".len(), 4096 + 1);
    let long_name = format!("/{}", "z".repeat(256));
    for long in [&long_path, &just_too_long, &long_name] {
        let (code, text) = add_codex(&scratch, &[], Some(&format!("{long}:{good}")));
        assert_eq!(code, Some(42), "{} byte entry: {text}", long.len());

        let (code, text) = add_codex(&scratch, &[], Some(&format!("{long}:{none}")));
        assert_eq!(code, Some(1), "{} byte entry: {text}", long.len());
        assert!(text.contains("No such file or directory"), "{text}");
    }
}

/// A dead network mount in `PATH` does not hide a CLI in a later folder. Alone, its error is the one reported.
#[test]
fn path_lookup_goes_past_a_file_system_that_does_not_answer() {
    let strace_ok = Command::new(STRACE)
        .args(["-qq", "-o", "/dev/null", "true"])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !strace_ok {
        return;
    }
    let scratch = path_scratch("path-errno");
    let good = scratch.root.join("good").display().to_string();
    let net = scratch.root.join("net");
    fs::create_dir(&net).expect("create net");
    let net_cli = net.join("codex").display().to_string();
    let net = net.display().to_string();
    let trace = scratch.root.join("errno.trace").display().to_string();
    // EIO shows that an error outside the list still ends the lookup.
    for (errno, os_error, skipped) in [
        ("ESTALE", 116, true),
        ("ENODEV", 19, true),
        ("ETIMEDOUT", 110, true),
        ("EIO", 5, false),
    ] {
        let inject = format!("inject=execve:error={errno}");
        let strace = [
            STRACE,
            "-f",
            "-qq",
            "-o",
            &trace,
            "-P",
            &net_cli,
            "-e",
            "trace=execve",
            "-e",
            &inject,
        ];
        for (path, starts) in [(format!("{net}:{good}"), skipped), (net.clone(), false)] {
            let (code, text) = add_codex(&scratch, &strace, Some(&path));
            let log = fs::read_to_string(&trace).expect("read trace");
            assert!(log.contains("INJECTED"), "{errno}: {log}");
            if starts {
                assert_eq!(code, Some(42), "{errno}: {text}");
            } else {
                assert_eq!(code, Some(1), "{errno}: {text}");
                assert!(
                    text.contains(&format!("os error {os_error}")),
                    "{errno}: {text}"
                );
            }
        }
    }
}
