use std::ffi::OsString;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use harness_switch::store::Store;
use harness_switch::usage::{AccountId, Usage, UsageUpdate, Window};

pub const SESSION: &str = "0b8f6a52-3d7e-4a19-8c24-6f1e9d7b5a30";
pub const INITIALIZE: &str = include_str!("../fixtures/initialize_request.json");
pub const REJECTED: &str = include_str!("../fixtures/rate_limit_rejected.json");
pub const ASSISTANT_LIMIT: &str = include_str!("../fixtures/assistant_limit.json");
pub const RESULT_LIMIT: &str = include_str!("../fixtures/result_limit.json");

pub const TIMEOUT: Duration = Duration::from_secs(20);
static COUNTER: AtomicUsize = AtomicUsize::new(0);
static SPAWN_LOCK: Mutex<()> = Mutex::new(());

pub fn wrapper_exe() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_harness-switch"))
}

/// The test process never writes the executable itself. A child that a parallel test forks holds the open file until it
/// starts its own program, and Linux refuses to start a file open for writing with "text file busy".
pub fn link_or_copy(from: &Path, to: &Path) {
    // The build and the test folders can be on different filesystems, as with Cargo's `build.build-dir`.
    if fs::hard_link(from, to).is_err() {
        copy(from, to);
    }
}

#[cfg(unix)]
fn copy(from: &Path, to: &Path) {
    let copied = Command::new("cp").args([from, to]).status();
    assert!(copied.expect("run cp").success(), "copy executable");
}

#[cfg(not(unix))]
fn copy(from: &Path, to: &Path) {
    fs::copy(from, to).expect("copy executable");
}

/// Creates an executable that the test then starts. As in `copy`, another program writes it.
#[cfg(unix)]
pub fn write_exec(path: &Path, bytes: &[u8], mode: u32) {
    let draft = path.with_added_extension("draft");
    fs::write(&draft, bytes).expect("write executable draft");
    let installed = Command::new("install")
        .args(["-m", &format!("{mode:o}")])
        .args([draft.as_path(), path])
        .status();
    assert!(
        installed.expect("run install").success(),
        "install executable"
    );
}

pub fn fake_exe() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_hs-fake-cli"))
}

pub struct Sandbox {
    pub cli: &'static str,
    pub root: PathBuf,
    pub home: PathBuf,
    pub config: PathBuf,
    pub data: PathBuf,
    pub state: PathBuf,
    pub fake_dir: PathBuf,
    pub bin: PathBuf,
    pub temp: PathBuf,
    alive: PathBuf,
}

impl Sandbox {
    pub fn new(name: &str) -> Self {
        Self::for_cli(name, "claude")
    }

    pub fn for_cli(name: &str, cli: &'static str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("{name}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let sandbox = Self {
            cli,
            home: root.join("home"),
            config: root.join("config.toml"),
            data: root.join("data"),
            state: root.join("state"),
            fake_dir: root.join("fake"),
            bin: root.join("bin"),
            temp: root.join("temp"),
            alive: root.join("alive"),
            root,
        };
        for dir in [
            &sandbox.home,
            &sandbox.fake_dir,
            &sandbox.bin,
            &sandbox.temp,
        ] {
            fs::create_dir_all(dir).expect("create sandbox dir");
        }
        fs::write(&sandbox.alive, "").expect("create the lock file");
        sandbox
    }

    pub fn home_of(&self, name: &str) -> PathBuf {
        self.root.join("homes").join(name)
    }

    /// Puts accounts in the pool whose login finished, unless the sandbox has a record of them already.
    pub fn write_config(&self, accounts: &[&str]) {
        let homes: Vec<String> = accounts
            .iter()
            .map(|name| {
                let home = self.home_of(name);
                fs::create_dir_all(&home).expect("create home");
                let label = home.file_name().and_then(|label| label.to_str());
                let id = AccountId::new(label.expect("account name"));
                if !self.store().file(&id).exists() {
                    let now = harness_switch::clock::now();
                    self.store().sign_in(&id, now).expect("finished login");
                    // Its CLI could not list its models, so no start asks it again for now.
                    let none = Default::default();
                    self.store().record_models(&id, none, now).expect("asked");
                }
                format!("'{}'", home.display())
            })
            .collect();
        self.write_raw_config(&format!(
            "[{}]\nbinary = '{}'\nhomes = [{}]\n",
            self.cli,
            fake_exe().display(),
            homes.join(", ")
        ));
    }

    pub fn prefer(&self, name: &str) {
        let status = self
            .wrapper(&[])
            .args(["account", "prefer", self.cli, name])
            .status()
            .expect("prefer");
        assert!(status.success());
    }

    pub fn write_raw_config(&self, text: &str) {
        fs::write(&self.config, text).expect("write config");
    }

    pub fn install_fake_as_claude(&self) {
        self.install_fake_as("claude");
    }

    pub fn install_fake_as(&self, cli: &str) {
        let name = format!("{cli}{}", std::env::consts::EXE_SUFFIX);
        link_or_copy(&fake_exe(), &self.bin.join(name));
    }

    /// A running CLI reads it again and again, so it is never there half written.
    pub fn set_behavior(&self, account: &str, behavior: &str) {
        let whole = self.fake_dir.join(format!("{account}.behavior"));
        let draft = whole.with_extension("draft");
        fs::write(&draft, behavior).expect("behavior");
        fs::rename(draft, whole).expect("behavior");
    }

    pub fn set_script(&self, account: &str, lines: &[String]) {
        fs::write(
            self.fake_dir.join(format!("{account}.script")),
            lines.join("\n"),
        )
        .expect("script");
    }

    pub fn seed(&self, account: &str, windows: &[(&str, f64, i64)], blocked_until: Option<i64>) {
        let windows = windows
            .iter()
            .map(|&(name, used, resets_at)| (name.to_owned(), Window::new(used, resets_at)))
            .collect();
        let update = UsageUpdate {
            windows,
            blocked_until,
        };
        self.store()
            .update(
                &AccountId::new(account),
                update,
                harness_switch::clock::now(),
            )
            .expect("seed usage");
    }

    pub fn fake_note(&self, file: &str) -> String {
        fs::read_to_string(self.fake_dir.join(file)).unwrap_or_default()
    }

    /// How often a CLI that is `counting` got each signal so far, in the order of the names there.
    #[cfg(unix)]
    pub fn signals_of(&self, account: &str) -> Vec<usize> {
        let counts = self.fake_note(&format!("{account}.counts"));
        counts.split(' ').map_while(|n| n.parse().ok()).collect()
    }

    pub fn store(&self) -> Store {
        Store::new(&self.state, self.cli)
    }

    pub fn usage_of(&self, account: &str) -> Usage {
        self.store().load(&AccountId::new(account))
    }

    /// Whether the `working` CLI of `account` ends within three seconds.
    #[cfg(unix)]
    pub fn stops_working(&self, account: &str) -> bool {
        self.lets_go(&format!("{account}.working"))
    }

    /// Whether the CLI that holds the lock on this file ends within three seconds.
    #[cfg(unix)]
    pub fn lets_go(&self, file: &str) -> bool {
        let held = fs::File::open(self.fake_dir.join(file)).expect("the CLI's lock");
        (0..300).any(|_| {
            thread::sleep(Duration::from_millis(10));
            held.try_lock().is_ok()
        })
    }

    pub fn decision_log(&self) -> String {
        fs::read_to_string(self.state.join(format!("{}.log", self.cli))).unwrap_or_default()
    }

    pub fn wrapper(&self, prefix: &[OsString]) -> Command {
        let mut command = match prefix.split_first() {
            Some((tool, rest)) => {
                let mut command = Command::new(tool);
                command.args(rest).arg(wrapper_exe());
                command
            }
            None => Command::new(wrapper_exe()),
        };
        self.configure(&mut command);
        command
    }

    /// The wrapper as the foreground job of a terminal of its own, whose keys are the command's stdin.
    #[cfg(target_os = "linux")]
    pub fn wrapper_at_a_terminal(&self, args: &[&str]) -> Command {
        let mut command = Command::new("/usr/bin/script");
        self.configure(&mut command);
        let quoted = |word: &str| format!("'{}'", word.replace('\'', r"'\''"));
        let wrapper = wrapper_exe();
        let mut words = vec!["exec".to_owned(), quoted(wrapper.to_str().expect("path"))];
        words.extend(args.iter().map(|arg| quoted(arg)));
        let line = words.join(" ");
        command
            .env("SHELL", "/bin/sh")
            .args(["-qec", &line, "/dev/null"]);
        command
    }

    pub fn configure(&self, command: &mut Command) {
        command
            .env("HARNESS_SWITCH_CONFIG", &self.config)
            .env("HARNESS_SWITCH_DATA_DIR", &self.data)
            .env("HARNESS_SWITCH_STATE_DIR", &self.state)
            .env("FAKE_DIR", &self.fake_dir)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("PATH", &self.bin)
            .env("TMPDIR", &self.temp)
            .env("TMP", &self.temp)
            .env("TEMP", &self.temp)
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CLAUDE_SECURESTORAGE_CONFIG_DIR")
            .env_remove("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST")
            .env_remove("ANTHROPIC_BASE_URL")
            .env_remove("ANTHROPIC_AUTH_TOKEN")
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("FAKE_CLAUDE_VERSION")
            .env_remove("FAKE_VERSION_GATE")
            .env_remove("CODEX_HOME")
            .env_remove("CODEX_ACCESS_TOKEN")
            .env_remove("CODEX_AGENT_IDENTITY_AUTHAPI_BASE_URL")
            .env_remove("CODEX_AUTHAPI_BASE_URL")
            .env_remove("CODEX_REFRESH_TOKEN_URL_OVERRIDE")
            .env_remove("CODEX_REVOKE_TOKEN_URL_OVERRIDE")
            .env_remove("CLOUD_CODE_URL")
            .env_remove("FAKE_EXIT")
            .env_remove("FAKE_LOGIN_EXIT")
            .env_remove("FAKE_IGNORE_APP_DATA_DIR")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_STATE_HOME")
            .stderr(Stdio::null());
    }

    pub fn stream_args(&self) -> Vec<String> {
        [
            "claude",
            "--output-format",
            "stream-json",
            "--verbose",
            "--input-format",
            "stream-json",
            &format!("--session-id={SESSION}"),
            "--model",
            "opus",
        ]
        .map(str::to_owned)
        .to_vec()
    }
}

impl Drop for Sandbox {
    /// A fake CLI ends once `fake_dir` is gone and holds `alive` until then. After that none can put a folder back.
    fn drop(&mut self) {
        let done = [
            retried(|| fs::remove_dir_all(&self.fake_dir)),
            retried(|| Ok(fs::File::open(&self.alive)?.try_lock()?)),
            retried(|| fs::remove_dir_all(&self.root)),
        ];
        let failed = done.into_iter().find_map(Result::err);
        assert!(
            failed.is_none() || thread::panicking(),
            "{} is left: {failed:?}",
            self.root.display()
        );
    }
}

fn retried(step: impl Fn() -> io::Result<()>) -> io::Result<()> {
    let started = Instant::now();
    loop {
        let done = step();
        if done.is_ok() || started.elapsed() > TIMEOUT {
            return done;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

pub fn line_of(fixture: &str) -> String {
    fixture.trim_end().to_owned()
}

pub fn user_message(text: &str) -> String {
    serde_json::json!({
        "type": "user",
        "message": { "role": "user", "content": text },
        "parent_tool_use_id": null,
        "session_id": "",
    })
    .to_string()
}

/// A child that a failed test does not leave behind, not even one that hangs. It could put the test's folder back.
pub struct Running(pub Child);

impl Running {
    /// `Child::wait_with_output`, with the child guarded until it has ended.
    pub fn output(mut self) -> Output {
        fn rest(pipe: Option<impl Read>) -> Vec<u8> {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                pipe.read_to_end(&mut bytes).expect("read the output");
            }
            bytes
        }
        drop(self.stdin.take());
        let (stdout, stderr) = (self.stdout.take(), self.stderr.take());
        let (stdout, stderr) = thread::scope(|scope| {
            let stderr = scope.spawn(|| rest(stderr));
            (rest(stdout), stderr.join().expect("stderr"))
        });
        let status = self.wait().expect("wait");
        Output {
            status,
            stdout,
            stderr,
        }
    }
}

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
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A process as `ps` shows it.
#[cfg(unix)]
pub struct Process {
    pub pid: nix::unistd::Pid,
    pub parent: u32,
    pub state: String,
    pub program: String,
}

#[cfg(unix)]
pub fn processes() -> Vec<Process> {
    let ps = Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,stat=,comm="])
        .output()
        .expect("ps");
    let process = |line: &str| {
        let mut fields = line.split_whitespace();
        Some(Process {
            pid: nix::unistd::Pid::from_raw(fields.next()?.parse().ok()?),
            parent: fields.next()?.parse().ok()?,
            state: fields.next()?.to_owned(),
            program: fields.next()?.rsplit('/').next()?.to_owned(),
        })
    };
    let lines = String::from_utf8_lossy(&ps.stdout);
    lines.lines().filter_map(process).collect()
}

pub struct Host {
    child: Running,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    pub seen: Vec<String>,
}

impl Host {
    pub fn start(command: Command) -> Self {
        Self::start_with(command, |child, lines| {
            let stdout = child.stdout.take().expect("stdout");
            thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if lines.send(line).is_err() {
                        break;
                    }
                }
            });
        })
    }

    fn start_with(mut command: Command, read: impl FnOnce(&mut Child, Sender<String>)) -> Self {
        // macOS lacks pipe2(O_CLOEXEC), so concurrent spawns can inherit a sibling's stdin write
        // end before fcntl(FD_CLOEXEC) runs and deadlock Host::finish.
        let child = {
            let _guard = SPAWN_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("start wrapper")
        };
        let mut child = Running(child);
        let (tx, lines) = mpsc::channel();
        read(&mut child, tx);
        let stdin = child.stdin.take();
        Self {
            child,
            stdin,
            lines,
            seen: Vec::new(),
        }
    }

    pub fn send(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().expect("stdin open");
        writeln!(stdin, "{line}").expect("write to wrapper");
        stdin.flush().expect("flush");
    }

    /// Sends from another thread and then closes, so a wrapper that stops reading fails the next `read_until` instead of
    /// holding the test here.
    pub fn send_all_and_close(&mut self, lines: Vec<String>) {
        let mut stdin = self.stdin.take().expect("stdin open");
        thread::spawn(move || {
            for line in lines {
                if writeln!(stdin, "{line}").is_err() {
                    break;
                }
            }
        });
    }

    pub fn read_until_type(&mut self, kind: &str) {
        self.read_until(&format!("`type` {kind}"), |line| type_of(line) == kind);
    }

    pub fn read_until(&mut self, what: &str, is_last: impl Fn(&str) -> bool) {
        loop {
            let line = self
                .lines
                .recv_timeout(TIMEOUT)
                .unwrap_or_else(|_| panic!("timed out waiting for {what}; saw {:#?}", self.seen));
            let done = is_last(&line);
            self.seen.push(line);
            if done {
                return;
            }
        }
    }

    #[cfg(unix)]
    pub fn terminate_wrapper(&self) {
        let pid = nix::unistd::Pid::from_raw(i32::try_from(self.child.id()).expect("pid"));
        nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).expect("signal wrapper");
    }

    /// The wrapper's children, each with its state and its program as `ps` shows them.
    #[cfg(unix)]
    pub fn children(&self) -> Vec<(nix::unistd::Pid, String, String)> {
        let all = processes().into_iter();
        all.filter(|process| process.parent == self.child.id())
            .map(|process| (process.pid, process.state, process.program))
            .collect()
    }

    #[cfg(unix)]
    pub fn child_pid(&self, program: &str) -> nix::unistd::Pid {
        let mut children = self.children().into_iter();
        let child = children.find(|(_, _, name)| name == program);
        child.unwrap_or_else(|| panic!("no {program}")).0
    }

    /// `None` once the wrapper has reaped it.
    #[cfg(unix)]
    pub fn child_state(&self, child: nix::unistd::Pid) -> Option<String> {
        let mut children = self.children().into_iter();
        children
            .find(|(pid, ..)| *pid == child)
            .map(|(_, state, _)| state)
    }

    /// Ends the wrapper with SIGKILL, as a caller's timeout does.
    #[cfg(unix)]
    pub fn kill_wrapper(&mut self) {
        self.child.kill().expect("kill wrapper");
        self.child.wait().expect("wait for wrapper");
    }

    pub fn finish(mut self) -> (Vec<String>, ExitStatus) {
        self.stdin = None;
        self.wait()
    }

    pub fn wait(mut self) -> (Vec<String>, ExitStatus) {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(remaining) {
                Ok(line) => self.seen.push(line),
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => panic!(
                    "timed out waiting for wrapper {} stdout to close; saw {:#?}",
                    self.child.id(),
                    self.seen
                ),
            }
        }
        loop {
            if let Some(status) = self.child.try_wait().expect("wait for wrapper") {
                return (self.seen, status);
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for wrapper {} to exit; saw {:#?}",
                self.child.id(),
                self.seen
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

pub fn type_of(line: &str) -> String {
    serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .and_then(|value| value["type"].as_str().map(str::to_owned))
        .unwrap_or_default()
}

#[test]
fn a_sandboxed_command_finds_only_the_fake_cli_and_no_home_of_the_user() {
    let sandbox = Sandbox::new("sandbox-env");
    let command = sandbox.wrapper(&[]);
    let env: std::collections::BTreeMap<_, _> = command.get_envs().collect();
    let set = |name: &str| env.get(std::ffi::OsStr::new(name)).copied().flatten();
    let path = set("PATH").expect("PATH is set");
    assert_eq!(
        std::env::split_paths(path).collect::<Vec<_>>(),
        std::slice::from_ref(&sandbox.bin)
    );
    for name in ["HOME", "USERPROFILE"] {
        assert_eq!(set(name), Some(sandbox.home.as_os_str()), "{name}");
    }
    for name in ["TMPDIR", "TMP", "TEMP"] {
        assert_eq!(set(name), Some(sandbox.temp.as_os_str()), "{name}");
    }
    for name in harness_switch::adapter::ADAPTERS
        .iter()
        .filter_map(|adapter| adapter.home_env)
    {
        assert_eq!(
            env.get(std::ffi::OsStr::new(name)),
            Some(&None),
            "the caller's {name} reaches the wrapper"
        );
    }
}

#[test]
fn a_sandbox_leaves_no_folder_behind() {
    let sandbox = Sandbox::new("sandbox-gone");
    let root = sandbox.root.clone();
    sandbox.write_config(&["acctA"]);
    assert!(sandbox.home_of("acctA").is_dir());
    drop(sandbox);
    assert!(!root.exists(), "{} is left", root.display());
}

#[test]
fn a_sandbox_of_a_test_that_panics_leaves_no_folder_behind() {
    let mut root = PathBuf::new();
    let test = std::panic::AssertUnwindSafe(|| {
        let sandbox = Sandbox::new("sandbox-panic");
        root.clone_from(&sandbox.root);
        assert!(root.is_dir());
        std::panic::resume_unwind(Box::new("the test failed"));
    });
    let panic = std::panic::catch_unwind(test).expect_err("a panic");
    assert_eq!(panic.downcast_ref(), Some(&"the test failed"));
    assert!(!root.exists(), "{} is left", root.display());
}

#[test]
fn a_sandbox_a_cli_still_writes_to_leaves_no_folder_behind() {
    let sandbox = Sandbox::new("sandbox-busy");
    let (root, busy) = (sandbox.root.clone(), sandbox.fake_dir.clone());
    let (tx, writing) = mpsc::channel();
    let cli = thread::spawn(move || {
        let started = Instant::now();
        for n in 0.. {
            let _ = fs::write(busy.join(n.to_string()), "");
            let _ = tx.send(());
            if started.elapsed() > Duration::from_millis(200) {
                break;
            }
        }
    });
    writing.recv().expect("the CLI at work");
    drop(sandbox);
    cli.join().expect("the CLI ends");
    assert!(!root.exists(), "{} is left", root.display());
}

#[test]
fn a_cli_that_is_about_to_end_cannot_put_the_folder_back() {
    let sandbox = Sandbox::new("sandbox-back");
    let (root, fake) = (sandbox.root.clone(), sandbox.fake_dir.clone());
    let alive = fs::File::open(&sandbox.alive).expect("open");
    alive.lock_shared().expect("lock");
    let cli = thread::spawn(move || {
        while fake.exists() {
            thread::sleep(Duration::from_millis(1));
        }
        thread::sleep(Duration::from_millis(100));
        let _ = fs::create_dir_all(fake.with_file_name("homes").join("acctA"));
        drop(alive);
    });
    drop(sandbox);
    cli.join().expect("the CLI ends");
    assert!(!root.exists(), "{} is left", root.display());
}

#[test]
fn a_host_that_fails_as_it_starts_ends_its_wrapper_and_leaves_no_folder_behind() {
    let neighbour = Sandbox::new("host-failed");
    let kept = neighbour.root.join("kept");
    fs::write(&kept, "kept").expect("a file of another test");
    let sandbox = Sandbox::new("host-failed");
    let root = sandbox.root.clone();
    sandbox.write_config(&["acctA"]);
    let mut command = sandbox.wrapper(&[]);
    command.args(sandbox.stream_args());
    let mut started = None;
    let start = std::panic::AssertUnwindSafe(|| {
        Host::start_with(command, |child, _| {
            started = child.stdin.take().map(|stdin| (child.id(), stdin));
            std::panic::resume_unwind(Box::new("no thread"));
        })
    });
    let panic = std::panic::catch_unwind(start).err().expect("a panic");
    assert_eq!(panic.downcast_ref(), Some(&"no thread"));
    let (pid, mut stdin) = started.expect("the wrapper's stdin");
    #[cfg(unix)]
    {
        use nix::{errno::Errno, sys::wait, unistd::Pid};
        let wrapper = Pid::from_raw(i32::try_from(pid).expect("pid"));
        let left = wait::waitpid(wrapper, Some(wait::WaitPidFlag::WNOHANG));
        assert_eq!(left, Err(Errno::ECHILD), "nobody waited for the wrapper");
    }
    // The wrapper reads this for as long as it runs. A child that another test just forked can hold it for a moment.
    let ended = (0..100).any(|_| {
        thread::sleep(Duration::from_millis(10));
        stdin.write_all(b"\n").is_err()
    });
    assert!(ended, "the wrapper {pid} still runs");
    drop(sandbox);
    assert!(!root.exists(), "{} is left", root.display());
    let kept = fs::read_to_string(kept).expect("the other test's file");
    assert_eq!(kept, "kept");
}

#[test]
fn a_guarded_child_gives_all_it_printed_and_its_exit_code() {
    let sandbox = Sandbox::new("guarded-output");
    let mut command = sandbox.wrapper(&[]);
    command.arg("--help").stdin(Stdio::piped());
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let plain = command.output().expect("run wrapper");
    let guarded = Running(command.spawn().expect("run wrapper")).output();
    assert!(!plain.stdout.is_empty());
    assert_eq!(guarded, plain);
}
