use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use harness_switch::store::Store;
use harness_switch::usage::{AccountId, Usage, UsageUpdate, Window};

pub const SESSION: &str = "0b8f6a52-3d7e-4a19-8c24-6f1e9d7b5a30";
pub const INITIALIZE: &str = include_str!("../fixtures/initialize_request.json");
pub const REJECTED: &str = include_str!("../fixtures/rate_limit_rejected.json");
pub const ASSISTANT_LIMIT: &str = include_str!("../fixtures/assistant_limit.json");
pub const RESULT_LIMIT: &str = include_str!("../fixtures/result_limit.json");

const TIMEOUT: Duration = Duration::from_secs(20);
static COUNTER: AtomicUsize = AtomicUsize::new(0);

pub fn wrapper_exe() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_harness-switch"))
}

/// A hard link, not a copy: writing an executable while parallel tests fork can fail with "text file busy".
pub fn link_or_copy(from: &Path, to: &Path) {
    if fs::hard_link(from, to).is_err() {
        fs::copy(from, to).expect("copy executable");
    }
}

pub fn fake_exe() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_hs-fake-cli"))
}

/// A throwaway world: own HOME, config, data and state directories, plus the fake CLI's notes directory.
pub struct Sandbox {
    /// The CLI this sandbox configures: the config table, state folder and log carry its name.
    pub cli: &'static str,
    pub root: PathBuf,
    pub home: PathBuf,
    pub config: PathBuf,
    pub data: PathBuf,
    pub state: PathBuf,
    pub fake_dir: PathBuf,
    pub bin: PathBuf,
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
            root,
        };
        for dir in [&sandbox.home, &sandbox.fake_dir, &sandbox.bin] {
            fs::create_dir_all(dir).expect("create sandbox dir");
        }
        sandbox
    }

    /// Where the config file's `homes` live in tests that list homes explicitly.
    pub fn home_of(&self, name: &str) -> PathBuf {
        self.root.join("homes").join(name)
    }

    /// Writes a config that runs the fake CLI on the given explicit homes.
    pub fn write_config(&self, accounts: &[&str]) {
        let homes: Vec<String> = accounts
            .iter()
            .map(|name| {
                let home = self.home_of(name);
                fs::create_dir_all(&home).expect("create home");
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

    pub fn write_raw_config(&self, text: &str) {
        fs::write(&self.config, text).expect("write config");
    }

    /// Puts the fake CLI on a private PATH under the name the real CLI has.
    pub fn install_fake_as_claude(&self) {
        self.install_fake_as("claude");
    }

    pub fn install_fake_as(&self, cli: &str) {
        let name = format!("{cli}{}", std::env::consts::EXE_SUFFIX);
        link_or_copy(&fake_exe(), &self.bin.join(name));
    }

    pub fn set_behavior(&self, account: &str, behavior: &str) {
        fs::write(self.fake_dir.join(format!("{account}.behavior")), behavior).expect("behavior");
    }

    /// The stdout lines the fake CLI prints for a turn on `account`.
    pub fn set_script(&self, account: &str, lines: &[String]) {
        fs::write(
            self.fake_dir.join(format!("{account}.script")),
            lines.join("\n"),
        )
        .expect("script");
    }

    /// Records usage for `account` as if its CLI had just reported it.
    pub fn seed(&self, account: &str, windows: &[(&str, f64, i64)], blocked_until: Option<i64>) {
        let windows = windows
            .iter()
            .map(|&(name, used, resets_at)| (name.to_owned(), Window { used, resets_at }))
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

    pub fn store(&self) -> Store {
        Store::new(&self.state, self.cli)
    }

    pub fn usage_of(&self, account: &str) -> Usage {
        self.store().load(&AccountId::new(account))
    }

    pub fn decision_log(&self) -> String {
        fs::read_to_string(self.state.join(format!("{}.log", self.cli))).unwrap_or_default()
    }

    /// The wrapper command, optionally behind a tracer such as strace.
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

    /// Points a command at this sandbox and hides the real user's environment from it.
    pub fn configure(&self, command: &mut Command) {
        command
            .env("HARNESS_SWITCH_CONFIG", &self.config)
            .env("HARNESS_SWITCH_DATA_DIR", &self.data)
            .env("HARNESS_SWITCH_STATE_DIR", &self.state)
            .env("FAKE_DIR", &self.fake_dir)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("PATH", &self.bin)
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CLAUDE_SECURESTORAGE_CONFIG_DIR")
            .env_remove("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST")
            .env_remove("ANTHROPIC_BASE_URL")
            .env_remove("ANTHROPIC_AUTH_TOKEN")
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("FAKE_CLAUDE_VERSION")
            .env_remove("CODEX_HOME")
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

/// Plays the part of T3 Code: owns the wrapper's stdin and stdout.
pub struct Host {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    pub seen: Vec<String>,
}

impl Host {
    pub fn start(mut command: Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start wrapper");
        let stdout = child.stdout.take().expect("stdout");
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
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

    /// Collects output until a line of the given `type` arrives.
    pub fn read_until_type(&mut self, kind: &str) {
        self.read_until(&format!("`type` {kind}"), |line| type_of(line) == kind);
    }

    /// Collects output until a line satisfies `is_last`.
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

    /// Closes stdin, collects the rest of the output and returns the exit status.
    pub fn finish(mut self) -> (Vec<String>, ExitStatus) {
        self.stdin = None;
        self.wait()
    }

    /// Like `finish`, but leaves stdin open so only the wrapper's own decisions can end the run.
    pub fn wait(mut self) -> (Vec<String>, ExitStatus) {
        while let Ok(line) = self.lines.recv_timeout(TIMEOUT) {
            self.seen.push(line);
        }
        let status = self.child.wait().expect("wait for wrapper");
        (self.seen, status)
    }
}

pub fn type_of(line: &str) -> String {
    serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .and_then(|value| value["type"].as_str().map(str::to_owned))
        .unwrap_or_default()
}
