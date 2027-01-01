use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::process::{Command, Stdio};

use harness_switch::sessions::Sessions;
use harness_switch::usage::AccountId;

use crate::sandbox::{Host, Running, Sandbox};

pub const FAR_RESET: i64 = 4_102_444_800;
const FAR_WEEK: i64 = 4_103_049_600;
const UPDATED: &str = include_str!("../fixtures/codex_rate_limits_updated.json");
const REACHED: &str = include_str!("../fixtures/codex_rate_limits_reached.json");
pub const INITIALIZE: &str =
    r#"{"id":1,"method":"initialize","params":{"clientInfo":{"name":"t","version":"0"}}}"#;
/// The session the stub names in `exec --json`.
const THREAD: &str = "01a2a402-0000-7000-8000-000000000001";
const TURN_START: &str = r#"{"id":2,"method":"turn/start","params":{"threadId":"t","input":[]}}"#;

pub fn sandbox(name: &str) -> Sandbox {
    let sandbox = Sandbox::for_cli(name, "codex");
    let accounts = ["acctA", "acctB"];
    sandbox.write_config(&accounts);
    // Keep the check's input and output out of the host's transcript.
    for account in accounts {
        sandbox
            .store()
            .checked(&AccountId::new(account), harness_switch::clock::now())
            .expect("recent check");
    }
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

/// The wrapper looks for a prompt in these bytes and must change none of them, also not in a last line that no newline ends.
#[test]
fn app_server_gets_the_hosts_bytes_unchanged_before_and_after_the_first_prompt() {
    let sandbox = sandbox("app-server-stdin");
    let long = format!(
        r#"{{"id":3,"method":"x","params":"{}"}}"#,
        "é".repeat(200_000)
    );
    let lines = [
        "not json",
        " {\"id\" : 1}\r",
        INITIALIZE,
        &long,
        TURN_START,
        "",
        &long,
        "{\"id\":4",
    ];
    let mut child = Running(
        sandbox
            .wrapper(&[])
            .args(["codex", "app-server"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("run wrapper"),
    );
    let mut stdin = child.stdin.take().expect("stdin");
    let sent = lines.join("\n");
    std::io::Write::write_all(&mut stdin, sent.as_bytes()).expect("send");
    drop(stdin);
    assert!(child.wait().expect("wait").success());
    let got = fs::read(sandbox.fake_dir.join("acctA.raw")).expect("what the CLI read");
    assert!(
        got == sent.as_bytes(),
        "{} of {} bytes",
        got.len(),
        sent.len()
    );
}

/// An app can give the app server a socket as its stdin. The prompt must arrive without another line from the app.
#[cfg(unix)]
#[test]
fn app_server_gets_a_prompt_from_a_socket_before_the_host_sends_more() {
    let sandbox = sandbox("app-server-socket");
    let (mut host, stdin) = std::os::unix::net::UnixStream::pair().expect("socket pair");
    // Sent before the start, so the wrapper has passed it on and waits for more before the CLI reads.
    let sent = format!("{INITIALIZE}\n{TURN_START}\n");
    std::io::Write::write_all(&mut host, sent.as_bytes()).expect("send");
    let mut child = Running(
        sandbox
            .wrapper(&[])
            .args(["codex", "app-server"])
            .stdin(std::os::fd::OwnedFd::from(stdin))
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("run wrapper"),
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut got = String::new();
    while got != sent && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
        got = sandbox.fake_note("acctA.raw");
    }
    drop(host);
    assert!(child.wait().expect("wait").success());
    assert_eq!(got, sent, "what arrived while the host waited");
}

#[test]
fn app_server_limit_blocks_the_account_without_switching_and_the_next_launch_uses_another() {
    let sandbox = sandbox("app-server-limited");
    sandbox.set_behavior("acctA", "limited");
    let lines = run_app_server(&sandbox, &[]);

    let printed = String::from_utf8(written_by(&sandbox, "acctA")).expect("utf-8");
    let full = r#""usedPercent":100"#;
    assert!(printed.contains(full));
    // acctB can still take work, although it has no reading.
    let expected = printed.replace(full, r#""usedPercent":99"#);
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

/// A `codex exec --json` run whose CLI is at work.
#[cfg(unix)]
fn exec_at_work(sandbox: &Sandbox) -> Host {
    sandbox.set_behavior("acctA", "working");
    let mut command = sandbox.wrapper(&[]);
    command.args(["codex", "exec", "--json", "hi"]);
    let mut host = Host::start(command);
    host.read_until("the CLI at work", |line| line == "working");
    host
}

#[cfg(unix)]
#[test]
fn killing_an_exec_json_run_kills_its_cli() {
    let sandbox = sandbox("exec-killed");
    exec_at_work(&sandbox).kill_wrapper();
    assert!(sandbox.stops_working("acctA"), "the CLI works on alone");
    assert_eq!(crate::starts::starts(&sandbox), [1, 0]);
}

/// Its stdin comes through the wrapper, so it ends too. Codex 0.179.0 then ends by itself, but this CLI does not look.
#[cfg(unix)]
#[test]
fn killing_an_app_server_in_a_turn_kills_its_cli() {
    let sandbox = sandbox("app-server-killed");
    sandbox.set_behavior("acctA", "working");
    let mut command = sandbox.wrapper(&[]);
    command.args(["codex", "app-server"]);
    let mut host = Host::start(command);
    host.send(INITIALIZE);
    host.send(TURN_START);
    host.read_until("the CLI at work", |line| line == "working");
    host.kill_wrapper();
    assert!(sandbox.stops_working("acctA"), "the CLI works on alone");
    assert_eq!(crate::starts::starts(&sandbox), [1, 0]);
}

#[cfg(unix)]
#[test]
fn an_exec_json_run_ends_by_the_signal_that_ended_its_cli() {
    use std::os::unix::process::ExitStatusExt;
    let sandbox = sandbox("exec-signal");
    let host = exec_at_work(&sandbox);
    host.terminate_wrapper();
    assert_eq!(host.wait().1.signal(), Some(15));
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
    // Before it, the wrapper can have asked that CLI how the last run ended.
    let named = |account: &&str| {
        printed.starts_with(&format!("acct={account}\n"))
            || !printed.is_empty() && written_by(sandbox, account).ends_with(&output.stdout)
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
    let mut run = Running(
        sandbox
            .wrapper(&[])
            .args(["codex", "exec", "--json", "hi"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("start wrapper"),
    );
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
    let before = sandbox.usage_of("acctA");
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
    assert_eq!(sandbox.usage_of("acctA"), before);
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

/// Two chats of one app server on acctA, which is at its limit, while acctB has room. The turn of `busy` runs.
struct TwoChats<'a> {
    sandbox: &'a Sandbox,
    host: Host,
    limited: String,
    busy: String,
    busy_turn: String,
}

pub fn request(id: u32, method: &str, params: serde_json::Value) -> String {
    serde_json::json!({"id": id, "method": method, "params": params}).to_string()
}

pub fn turn(id: u32, thread: &str, text: &str) -> String {
    let input = serde_json::json!([{"type": "text", "text": text}]);
    request(
        id,
        "turn/start",
        serde_json::json!({"threadId": thread, "input": input}),
    )
}

/// What the busy chat may do on the machine, as only its last turn said it.
fn sandbox_policy() -> serde_json::Value {
    serde_json::json!({"type": "workspaceWrite", "networkAccess": false, "writableRoots": ["/w"]})
}

impl<'a> TwoChats<'a> {
    fn start(sandbox: &'a Sandbox) -> Self {
        Self::start_with(sandbox, "wait")
    }

    /// `text` is the prompt of the busy chat.
    fn start_with(sandbox: &'a Sandbox, text: &str) -> Self {
        sandbox.set_behavior("acctA", "limited");
        let stderr = fs::File::create(sandbox.fake_dir.join("stderr")).expect("stderr");
        let mut command = sandbox.wrapper(&[]);
        command.args(["codex", "app-server"]).stderr(stderr);
        let mut host = Host::start(command);
        host.send(INITIALIZE);
        host.send(r#"{"method":"initialized"}"#);
        let mut open = |id, params| {
            host.send(&request(id, "thread/start", params));
            answer_of(&mut host, id)["result"]["thread"]["id"]
                .as_str()
                .expect("a thread")
                .to_owned()
        };
        let config = serde_json::json!({"mcp_servers.host": {"url": "stub"}});
        let limited = open(2, serde_json::json!({"config": config}));
        let busy = open(3, serde_json::json!({}));
        let mut prompt: serde_json::Value =
            serde_json::from_str(&turn(4, &busy, text)).expect("json");
        prompt["params"]["sandboxPolicy"] = sandbox_policy();
        host.send(&prompt.to_string());
        let busy_turn = answer_of(&mut host, 4)["result"]["turn"]["id"]
            .as_str()
            .expect("a turn")
            .to_owned();
        Self {
            sandbox,
            host,
            limited,
            busy,
            busy_turn,
        }
    }

    /// Sends a prompt to the chat at the limit and waits until the log says why the host has yet to hear of it.
    fn hit_the_limit(&mut self, waits_for: &str) {
        self.host.send(&turn(5, &self.limited, "hi"));
        answer_of(&mut self.host, 5);
        self.wait_for_log(&format!("switch-waits account=acctA reason={waits_for}"));
    }

    fn wait_for_log(&self, entry: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !self.sandbox.decision_log().contains(entry) {
            let log = self.sandbox.decision_log();
            assert!(std::time::Instant::now() < deadline, "no {entry} in {log}");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Everything the host has got of the limited chat so far, once its turn is over.
    fn limited_turn(&mut self) -> Vec<serde_json::Value> {
        let limited = self.limited.clone();
        let ends = |line: &str| line.contains("turn/completed") && line.contains(&limited);
        if !self.host.seen.iter().any(|line| ends(line)) {
            self.host.read_until("the end of the turn", ends);
        }
        let seen = json(&self.host.seen);
        let of_limited = |line: &serde_json::Value| line["params"]["threadId"] == limited.as_str();
        seen.into_iter().filter(of_limited).collect()
    }

    /// What the app gets for a prompt in the chat that was at the limit, up to the end of the turn.
    fn prompt(&mut self, id: u32, text: &str) -> Vec<serde_json::Value> {
        let from = self.host.seen.len();
        self.host.send(&turn(id, &self.limited, text));
        let ends = |line: &str| line.contains("turn/completed") && line.contains(&self.limited);
        self.host.read_until("the end of the turn", ends);
        let seen = json(&self.host.seen[from..]);
        let of_limited = |line: &serde_json::Value| line["params"]["threadId"] == *self.limited;
        seen.into_iter().filter(of_limited).collect()
    }

    /// Lets the turn that ran through the other chat's limit go on, and returns what it still prints.
    fn finish_busy(&mut self) -> Vec<serde_json::Value> {
        let from = self.host.seen.len();
        let params = serde_json::json!({"threadId": self.busy, "expectedTurnId": self.busy_turn, "input": []});
        self.host.send(&request(9, "turn/steer", params));
        let ends = |line: &str| line.contains("turn/completed") && line.contains(&self.busy);
        self.host
            .read_until("the end of the other chat's turn", ends);
        json(&self.host.seen[from..])
    }

    /// The running turn ends as it would without the other chat's limit: once, completed, on the account it began on.
    fn assert_busy_turn_is_whole(&mut self) {
        let of_busy = |line: &&serde_json::Value| line["params"]["threadId"] == self.busy.as_str();
        let before = json(&self.host.seen);
        let methods: Vec<_> = before
            .iter()
            .filter(of_busy)
            .map(|it| &it["method"])
            .collect();
        assert_eq!(methods, ["turn/started"], "nothing ended it");
        let after = self.finish_busy();
        let done = after.last().expect("the end of the turn");
        assert_eq!(done["params"]["turn"]["id"], self.busy_turn.as_str());
        assert_eq!(done["params"]["turn"]["status"], "completed");
        assert_eq!(text_of(&after), "ok from acctA");
    }

    /// The limited chat goes on on acctB, with one limit before that whose reset is now.
    fn assert_goes_on_on_the_other_account(&mut self) {
        let held = self.limited_turn();
        let limits = limits_of(&held);
        assert!(
            matches!(&limits[..], [error, end] if error == end && says_now(error)),
            "{limits:?}"
        );
        let next = self.prompt(20, "Continue where you left off.");
        assert_eq!(
            (text_of(&next).as_str(), limits_of(&next)),
            ("ok from acctB", vec![])
        );
        self.assert_no_request_went_twice();
    }

    /// Each request of the host's reached one process, got one answer, and nothing of the wrapper's own reached the host.
    fn assert_no_request_went_twice(&self) {
        let seen = json(&self.host.seen);
        let got: Vec<_> = ["acctA", "acctB"]
            .iter()
            .flat_map(|account| requests_to(self.sandbox, account))
            .collect();
        let sent = got.iter().filter(|line| line["id"].is_number());
        for request in sent.filter(|line| line["method"].is_string()) {
            let id = &request["id"];
            let times = got.iter().filter(|line| line["id"] == *id).count();
            let answers = seen.iter().filter(|line| line["id"] == *id).count();
            assert_eq!((times, answers), (1, 1), "{request}");
        }
        assert_eq!(seen.iter().find(|line| is_the_wrappers(line)), None);
        let overlap = self.sandbox.fake_note("overlap");
        assert_eq!(overlap, "", "only one process may have the chats");
    }

    fn is_all_on_the_first_account(&self) {
        assert!(self.sandbox.fake_note("acctB.args").is_empty());
        assert!(!self.sandbox.decision_log().contains("switch from="));
    }
}

pub fn requests_to(sandbox: &Sandbox, account: &str) -> Vec<serde_json::Value> {
    let lines = sandbox.fake_note(&format!("{account}.stdin"));
    json(&lines.lines().map(str::to_owned).collect::<Vec<_>>())
}

/// Whether this is a request of the wrapper's own, or its answer. Other lines can hold the same text, such as in a path.
pub fn is_the_wrappers(line: &serde_json::Value) -> bool {
    let id = line["id"].as_str();
    id.is_some_and(|id| id.starts_with("harness-switch/"))
}

pub fn json(lines: &[String]) -> Vec<serde_json::Value> {
    let parse = |line: &String| serde_json::from_str(line).expect("json");
    lines.iter().map(parse).collect()
}

pub fn answer_of(host: &mut Host, id: u32) -> serde_json::Value {
    let is_answer = |line: &str| {
        serde_json::from_str::<serde_json::Value>(line)
            .is_ok_and(|line| line["id"] == id && line["method"].is_null())
    };
    host.read_until("an answer", is_answer);
    serde_json::from_str(host.seen.last().expect("the answer")).expect("json")
}

fn text_of(lines: &[serde_json::Value]) -> String {
    let deltas = lines
        .iter()
        .filter_map(|line| line["params"]["delta"].as_str());
    deltas.collect()
}

/// The text of each limit, both in the error and at the end of the turn, which T3 Code reads when the two differ.
fn limits_of(lines: &[serde_json::Value]) -> Vec<String> {
    let errors = lines
        .iter()
        .flat_map(|line| [&line["params"]["error"], &line["params"]["turn"]["error"]]);
    errors
        .filter(|error| error["codexErrorInfo"] == "usageLimitExceeded")
        .map(|error| error["message"].as_str().expect("a message").to_owned())
        .collect()
}

/// Whether the reset in this limit is at most a minute away, in the UTC of the stub.
fn says_now(limit: &str) -> bool {
    let now = harness_switch::clock::now();
    (-60..=70).any(|after| {
        let minutes = (now + after).rem_euclid(DAY) / 60;
        let (hour, minute) = (minutes / 60, minutes % 60);
        let half = if hour < 12 { "AM" } else { "PM" };
        let hour = (hour + 11) % 12 + 1;
        limit.ends_with(&format!("ry again at {hour}:{minute:02} {half}."))
    })
}

const OWN_RESET: &str = "Try again at Jan 1st, 2100 12:00 AM.";

#[test]
fn a_limited_app_server_chat_goes_on_on_another_account_once_no_other_chat_works() {
    let sandbox = sandbox("app-server-two-chats");
    let mut chats = TwoChats::start(&sandbox);
    chats.hit_the_limit("turn");
    chats.is_all_on_the_first_account();
    chats.assert_busy_turn_is_whole();
    chats.assert_goes_on_on_the_other_account();

    let to_new = requests_to(&sandbox, "acctB");
    let methods: Vec<_> = to_new
        .iter()
        .filter_map(|it| it["method"].as_str())
        .collect();
    assert_eq!(
        methods,
        [
            "initialize",
            "initialized",
            "thread/resume",
            "thread/goal/get",
            "thread/resume",
            "thread/settings/update",
            "thread/resume",
            "thread/goal/get",
            "turn/start"
        ]
    );
    assert_eq!(
        to_new[2]["params"],
        serde_json::json!({
            "threadId": chats.limited,
            "excludeTurns": true,
            "config": {"mcp_servers.host": {"url": "stub"}},
        }),
        "the host's own MCP servers come along"
    );
    assert_eq!(
        to_new[5]["params"],
        serde_json::json!({"threadId": chats.busy, "sandboxPolicy": sandbox_policy()}),
        "a resume alone loses the sandbox"
    );
    let log = sandbox.decision_log();
    assert!(log.contains("switch from=acctA to=acctB chats=2"), "{log}");
    assert!(!log.contains("switch-forced"), "it ended by itself: {log}");
    assert_eq!(chats.host.finish().1.code(), Some(0));
}

#[test]
fn an_app_server_that_does_not_end_with_its_input_is_stopped_before_the_next_one_starts() {
    let sandbox = sandbox("app-server-lingers");
    fs::write(sandbox.fake_dir.join("acctA.lingers"), "").expect("keep it");
    let mut chats = TwoChats::start(&sandbox);
    chats.hit_the_limit("turn");
    chats.assert_busy_turn_is_whole();
    chats.assert_goes_on_on_the_other_account();
    let log = sandbox.decision_log();
    assert!(log.contains("switch-forced account=acctA"), "{log}");
}

#[test]
fn a_background_command_keeps_the_chats_on_their_account_until_it_ends() {
    let sandbox = sandbox("app-server-background");
    let mut chats = TwoChats::start_with(&sandbox, "background");
    chats.hit_the_limit("background-command");
    chats.is_all_on_the_first_account();
    fs::write(sandbox.fake_dir.join("command-done"), "").expect("end the command");
    chats.assert_goes_on_on_the_other_account();
}

#[test]
fn a_question_keeps_the_chats_on_their_account_until_the_host_answers_it() {
    let sandbox = sandbox("app-server-question");
    let mut chats = TwoChats::start_with(&sandbox, "ask");
    chats.hit_the_limit("turn");
    // The lines themselves say it, so Codex is not asked. Everything else goes on.
    chats
        .host
        .send(&request(6, "model/list", serde_json::json!({})));
    answer_of(&mut chats.host, 6);
    chats.is_all_on_the_first_account();
    assert!(!requests_to(&sandbox, "acctA").iter().any(is_the_wrappers));
    chats
        .host
        .send(r#"{"id":"question","result":{"answers":{}}}"#);
    chats.assert_goes_on_on_the_other_account();
    let answers = |account| {
        let got = requests_to(&sandbox, account);
        got.iter().filter(|line| line["id"] == "question").count()
    };
    assert_eq!((answers("acctA"), answers("acctB")), (1, 0));
}

pub fn wait_for_note(sandbox: &Sandbox, file: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while sandbox.fake_note(file).is_empty() {
        assert!(std::time::Instant::now() < deadline, "no {file}");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn what_the_host_asks_while_the_old_app_server_ends_goes_to_the_new_one() {
    let sandbox = sandbox("app-server-request-at-the-end");
    let lingers = sandbox.fake_dir.join("acctA.lingers");
    fs::write(&lingers, "").expect("hold the old process");
    let mut chats = TwoChats::start(&sandbox);
    chats.hit_the_limit("turn");
    chats.assert_busy_turn_is_whole();
    wait_for_note(&sandbox, "acctA.lingering");
    chats
        .host
        .send(&request(10, "model/list", serde_json::json!({})));
    chats.host.send(&turn(11, &chats.busy, "more"));
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(sandbox.fake_note("acctB.args").is_empty(), "too late");
    fs::remove_file(&lingers).expect("let the old process end");
    for id in [10, 11] {
        answer_of(&mut chats.host, id);
    }
    chats.assert_goes_on_on_the_other_account();
    let to_new = requests_to(&sandbox, "acctB");
    let ids = to_new.iter().filter_map(|line| line["id"].as_u64());
    assert_eq!(ids.collect::<Vec<_>>(), [10, 11, 20]);
}

#[test]
fn what_the_host_asks_while_the_accounts_change_waits_for_the_new_one_in_order() {
    let sandbox = sandbox("app-server-request-in-between");
    let slow = sandbox.fake_dir.join("acctB.slow");
    fs::write(&slow, "").expect("hold the new process");
    let mut chats = TwoChats::start(&sandbox);
    chats.hit_the_limit("turn");
    chats.assert_busy_turn_is_whole();
    wait_for_note(&sandbox, "acctB.starting");
    chats
        .host
        .send(&request(10, "model/list", serde_json::json!({})));
    chats.host.send(&turn(11, &chats.busy, "more"));
    chats
        .host
        .send(&request(12, "model/list", serde_json::json!({})));
    std::thread::sleep(std::time::Duration::from_millis(100));
    fs::remove_file(&slow).expect("let the new process go on");
    for id in [10, 11, 12] {
        answer_of(&mut chats.host, id);
    }
    chats.assert_goes_on_on_the_other_account();
    let to_new = requests_to(&sandbox, "acctB");
    let ids: Vec<_> = to_new
        .iter()
        .filter_map(|line| line["id"].as_u64())
        .collect();
    assert_eq!(ids, [10, 11, 12, 20]);
}

/// What Codex answers to `get`, `set` or `clear` for the goal of `chat`.
fn goal(host: &mut Host, id: u32, what: &str, chat: &str) -> serde_json::Value {
    let mut params = serde_json::json!({"threadId": chat});
    if what == "set" {
        params["objective"] = "ship it".into();
        params["status"] = "paused".into();
    }
    host.send(&request(id, &format!("thread/goal/{what}"), params));
    answer_of(host, id)["result"].take()
}

/// Each account keeps its own copy of a goal, so the first one still has what was deleted on the second.
#[test]
fn chats_come_back_to_an_account_with_the_goals_they_have_by_then() {
    let sandbox = sandbox("app-server-goals");
    sandbox.set_behavior("acctB", "limited");
    let mut chats = TwoChats::start(&sandbox);
    let (deleted, kept) = (chats.limited.clone(), chats.busy.clone());
    goal(&mut chats.host, 30, "set", &deleted);
    goal(&mut chats.host, 31, "set", &kept);
    chats.hit_the_limit("turn");
    chats.finish_busy();
    chats.limited_turn();
    for (id, chat) in [(32, &deleted), (33, &kept)] {
        let on_b = goal(&mut chats.host, id, "get", chat);
        assert_eq!(on_b["goal"]["objective"], "ship it");
    }
    goal(&mut chats.host, 34, "clear", &deleted);

    sandbox.set_behavior("acctA", "ok");
    let limit = sandbox.store().file(&AccountId::new("acctA"));
    fs::remove_file(limit).expect("end the limit of acctA");
    chats.prompt(35, "hi");
    let log = sandbox.decision_log();
    assert!(log.contains("switch from=acctB to=acctA chats=2"), "{log}");
    let back = goal(&mut chats.host, 36, "get", &deleted);
    assert_eq!(back, serde_json::json!({"goal": null}));
    let back = goal(&mut chats.host, 37, "get", &kept);
    assert_eq!(back["goal"]["objective"], "ship it");
    chats.assert_no_request_went_twice();
}

#[test]
fn chats_without_a_goal_move_to_an_account_where_goals_are_turned_off() {
    let sandbox = sandbox("app-server-goals-off");
    fs::write(sandbox.fake_dir.join("acctB.goalless"), "").expect("turn goals off");
    let mut chats = TwoChats::start(&sandbox);
    chats.hit_the_limit("turn");
    chats.assert_busy_turn_is_whole();
    chats.assert_goes_on_on_the_other_account();
}

/// What every open chat runs with, without the service tier of a subagent, which is that of the chat at the top.
fn settings_of_all(host: &mut Host, id: u32) -> Vec<serde_json::Value> {
    host.send(&request(id, "thread/loaded/list", serde_json::json!({})));
    let loaded = answer_of(host, id)["result"]["data"].take();
    let mut all = Vec::new();
    for (id, chat) in (id + 1..).zip(loaded.as_array().expect("a list")) {
        let params = serde_json::json!({"threadId": chat, "excludeTurns": true});
        host.send(&request(id, "thread/resume", params));
        let mut shown = answer_of(host, id)["result"].take();
        if shown["thread"]["parentThreadId"].is_string() {
            shown["serviceTier"].take();
        }
        shown["thread"] = chat.clone();
        all.push(shown);
    }
    all.sort_by_key(|shown| shown["thread"].to_string());
    all
}

/// An account that never had a multi-agent v2 subagent has to hear of it before it opens the chat that started it. Codex then
/// opens the subagent as that chat is, and takes no setting for it. `changes` is what the host sets in that chat meanwhile.
fn subagents_and_then<'a>(sandbox: &'a Sandbox, changes: &[serde_json::Value]) -> TwoChats<'a> {
    let mut chats = TwoChats::start(sandbox);
    chats.prompt(30, "spawn spawn");
    for (id, change) in (31..).zip(changes) {
        let mut params = change.clone();
        params["threadId"] = chats.limited.as_str().into();
        chats
            .host
            .send(&request(id, "thread/settings/update", params));
        answer_of(&mut chats.host, id);
    }
    chats
}

#[test]
fn a_limited_chat_goes_on_on_another_account_with_its_subagents() {
    let fast = serde_json::json!({"serviceTier": "priority"});
    let no_longer_fast = serde_json::json!({"serviceTier": null});
    let sandboxed = serde_json::json!({"sandboxPolicy": sandbox_policy()});
    let elsewhere = serde_json::json!({"cwd": "/elsewhere"});
    for changes in [
        vec![],
        vec![sandboxed.clone()],
        vec![fast.clone()],
        vec![fast, no_longer_fast, sandboxed],
        vec![elsewhere],
    ] {
        let sandbox = sandbox("app-server-subagents-move");
        let mut chats = subagents_and_then(&sandbox, &changes);
        let before = settings_of_all(&mut chats.host, 40);
        assert_eq!(before.len(), 4, "two chats, a subagent and its subagent");
        chats.hit_the_limit("turn");
        chats.assert_busy_turn_is_whole();
        let limit = |line: &str| line.contains("turn/completed") && line.contains("usageLimit");
        chats.host.read_until("the limit", limit);
        chats.assert_goes_on_on_the_other_account();
        let after = settings_of_all(&mut chats.host, 50);
        assert_eq!(after, before, "{changes:?}");
        chats.assert_no_request_went_twice();
        assert_eq!(chats.host.finish().1.code(), Some(0));
    }
}

/// The chat's folder is now the second one that it and its subagents work in, so it cannot get both back.
#[test]
fn chats_stay_when_no_account_could_open_a_subagent_as_it_was() {
    let sandbox = sandbox("app-server-subagents-stay");
    let changes = [serde_json::json!({"cwd": "/more"})];
    let mut chats = subagents_and_then(&sandbox, &changes);
    chats.hit_the_limit("turn");
    chats.finish_busy();
    chats.wait_for_log("switch-waits account=acctA reason=subagent-settings");
    chats.is_all_on_the_first_account();
    chats.host.send(&turn(40, &chats.busy, "still there?"));
    let started = answer_of(&mut chats.host, 40);
    assert!(started["result"]["turn"].is_object(), "{started}");
}

/// Codex takes no goal and no end of one for a multi-agent v2 subagent.
#[test]
fn chats_with_a_subagent_go_on_where_they_were_when_the_move_fails() {
    for (behavior, goal_on) in [
        ("lossy", None),
        ("ok", Some("acctA")),
        ("ok", Some("acctB")),
    ] {
        let sandbox = sandbox("app-server-subagent");
        sandbox.set_behavior("acctB", behavior);
        let mut chats = TwoChats::start(&sandbox);
        chats.prompt(30, "spawn");
        let loaded = request(31, "thread/loaded/list", serde_json::json!({}));
        chats.host.send(&loaded);
        let loaded = answer_of(&mut chats.host, 31)["result"]["data"].take();
        let subagent = loaded[2].as_str().expect("the subagent").to_owned();
        let its_goal = serde_json::json!({"objective": "ship it", "status": "paused"});
        if let Some(account) = goal_on {
            let goals = serde_json::json!({subagent.as_str(): its_goal});
            let file = sandbox.fake_dir.join(format!("{account}.goals"));
            fs::write(file, goals.to_string()).expect("give the subagent a goal");
        }
        chats.hit_the_limit("turn");
        sandbox.set_behavior("acctA", "ok");
        chats.finish_busy();
        chats.wait_for_log("switch-skipped account=acctA reason=no-account-left");

        chats.host.send(&turn(32, &chats.busy, "still there?"));
        let started = answer_of(&mut chats.host, 32);
        assert!(started["result"]["turn"].is_object(), "{started}");
        let next = chats.prompt(33, "Continue where you left off.");
        assert_eq!(text_of(&next), "ok from acctA", "{behavior} {goal_on:?}");
        let back = requests_to(&sandbox, "acctA");
        let recovery: Vec<_> = back
            .iter()
            .skip_while(|line| !is_the_wrappers(line) || line["method"] != "initialize")
            .take_while(|line| line["method"] != "thread/loaded/list")
            .collect();
        assert_eq!(
            recovery
                .iter()
                .filter(|line| line["method"] == "thread/resume")
                .count(),
            4,
            "all three chats resume, with the busy chat resumed again after restoring settings"
        );
        assert!(
            recovery.iter().all(|line| {
                !line["method"]
                    .as_str()
                    .is_some_and(|m| m.starts_with("thread/goal/"))
            }),
            "recovery must not depend on a goal read or write: {recovery:?}"
        );
        let kept = goal(&mut chats.host, 34, "get", &subagent);
        let has = goal_on == Some("acctA");
        assert_eq!(kept["goal"].is_object(), has, "{behavior} {goal_on:?}");
        chats.assert_no_request_went_twice();
        let log = sandbox.decision_log();
        assert!(
            log.contains("switch-skipped account=acctB reason=cannot-start"),
            "{log}"
        );
        assert_eq!(chats.host.finish().1.code(), Some(0));
    }
}

#[test]
fn when_the_other_account_does_not_take_the_chats_they_go_on_where_they_were() {
    for (behavior, why) in [
        ("broken", "codex-ended"),
        ("lossy", "a chat would lose its sandbox"),
    ] {
        let sandbox = sandbox("app-server-no-start");
        sandbox.set_behavior("acctB", behavior);
        let mut chats = TwoChats::start(&sandbox);
        chats.hit_the_limit("turn");
        chats.assert_busy_turn_is_whole();
        let limits = limits_of(&chats.limited_turn());
        assert!(
            matches!(&limits[..], [error, end] if error == end && error.ends_with(OWN_RESET)),
            "{behavior}: {limits:?}"
        );
        // The chats are open there again, with what they may do.
        sandbox.set_behavior("acctB", "ok");
        chats.host.send(&turn(10, &chats.busy, "wait"));
        answer_of(&mut chats.host, 10);
        let back = requests_to(&sandbox, "acctA");
        let restored = back
            .iter()
            .filter(|line| line["method"] == "thread/settings/update");
        let restored: Vec<_> = restored
            .map(|line| &line["params"]["sandboxPolicy"])
            .collect();
        assert_eq!(restored, [&sandbox_policy()], "{behavior}");
        chats.assert_no_request_went_twice();
        let log = sandbox.decision_log();
        assert!(
            log.contains("switch-skipped account=acctB reason=cannot-start"),
            "{log}"
        );
        assert!(
            log.contains("switch-skipped account=acctA reason=no-account-left"),
            "{log}"
        );
        assert_eq!(chats.host.finish().1.code(), Some(0));
        let stderr = sandbox.fake_note("stderr");
        assert!(stderr.contains(why), "{behavior}: {stderr}");
    }
}

#[test]
fn a_host_that_acts_on_the_limited_chat_gets_the_limit_as_codex_wrote_it() {
    let sandbox = sandbox("app-server-touched");
    let mut chats = TwoChats::start(&sandbox);
    chats.hit_the_limit("turn");
    let params = serde_json::json!({"threadId": chats.limited, "turnId": "acctA-turn-2"});
    chats.host.send(&request(6, "turn/interrupt", params));
    let limits = limits_of(&chats.limited_turn());
    assert!(
        limits.len() == 2 && limits.iter().all(|it| it.ends_with(OWN_RESET)),
        "{limits:?}"
    );
    // The chats still leave, so the next prompt does not end at the same limit.
    chats.finish_busy();
    chats.wait_for_log("switch from=acctA to=acctB");
    let next = chats.prompt(20, "again");
    assert_eq!(text_of(&next), "ok from acctB");
}

#[test]
fn an_app_server_with_something_that_would_not_come_along_keeps_its_chats() {
    let sandbox = sandbox("app-server-keeps");
    let mut chats = TwoChats::start_with(&sandbox, "background");
    chats
        .host
        .send(&request(6, "process/spawn", serde_json::json!({})));
    let limits = limits_of(&chats.prompt(5, "hi"));
    assert!(
        limits.len() == 2 && limits.iter().all(|it| it.ends_with(OWN_RESET)),
        "{limits:?}"
    );
    chats.is_all_on_the_first_account();
    assert!(!requests_to(&sandbox, "acctA").iter().any(is_the_wrappers));
}

#[test]
fn with_every_account_out_an_app_server_chat_shows_the_soonest_reset_while_another_chat_runs() {
    let sandbox = sandbox("app-server-two-chats-out");
    let sooner = FAR_RESET - 5 * 3600;
    sandbox.seed("acctB", &[("primary", 1.0, sooner)], Some(sooner));
    let mut chats = TwoChats::start(&sandbox);
    let limits = limits_of(&chats.prompt(5, "hi"));
    let soonest = "Try again at Dec 31st, 2099 7:00 PM.";
    assert!(
        matches!(&limits[..], [error, end] if error == end && error.ends_with(soonest)),
        "{limits:?}"
    );
    chats.assert_busy_turn_is_whole();
    chats.is_all_on_the_first_account();
}

#[test]
fn waiting_chats_stay_off_an_account_that_the_config_has_closed_since() {
    let sandbox = sandbox("app-server-closed-since");
    let mut chats = TwoChats::start(&sandbox);
    chats.hit_the_limit("turn");
    sandbox.write_config(&["acctA"]);
    chats.assert_busy_turn_is_whole();
    let limits = limits_of(&chats.limited_turn());
    assert!(
        limits.len() == 2 && limits.iter().all(|it| it.ends_with(OWN_RESET)),
        "{limits:?}"
    );
    chats.is_all_on_the_first_account();
}

#[test]
fn chats_move_to_an_account_added_since_when_all_others_are_out() {
    let sandbox = sandbox("app-server-added-since");
    sandbox.seed("acctB", &[("primary", 1.0, FAR_RESET)], Some(FAR_RESET));
    let mut chats = TwoChats::start(&sandbox);
    sandbox.write_config(&["acctA", "acctB", "acctC"]);
    chats.hit_the_limit("turn");
    chats.assert_busy_turn_is_whole();
    chats.limited_turn();
    let next = chats.prompt(20, "Continue where you left off.");
    assert_eq!(text_of(&next), "ok from acctC");
}

#[cfg(unix)]
#[test]
fn killing_a_wrapper_that_changed_accounts_kills_the_new_cli_too() {
    let sandbox = sandbox("app-server-moved-killed");
    let mut chats = TwoChats::start(&sandbox);
    chats.hit_the_limit("turn");
    chats.assert_busy_turn_is_whole();
    chats.assert_goes_on_on_the_other_account();
    let serving = fs::File::open(sandbox.fake_dir.join("serving")).expect("the CLI's lock");
    assert!(serving.try_lock().is_err());
    chats.host.kill_wrapper();
    assert!(sandbox.lets_go("serving"), "the CLI works on alone");
}

/// Codex 0.179.0's answer to `account/rateLimits/read` on a plan with no 5-hour window.
const WEEKLY_ONLY: &str = include_str!("../fixtures/codex_rate_limits_response_weekly_only.json");
const HOUR: i64 = 3_600;
const DAY: i64 = 24 * HOUR;
const FIVE_HOURS: i64 = 300;
const WEEK: i64 = 10_080;
const THIRTY_DAYS: i64 = 43_200;

/// Used percent, length in minutes and seconds until the reset.
type Reading = (i64, i64, i64);

fn put_windows(
    snapshot: &mut serde_json::Value,
    primary: Option<Reading>,
    secondary: Option<Reading>,
) {
    let window = |(used, minutes, resets_in): Reading| {
        serde_json::json!({
            "usedPercent": used,
            "windowDurationMins": minutes,
            "resetsAt": harness_switch::clock::now() + resets_in,
        })
    };
    snapshot["primary"] = primary.map_or(serde_json::Value::Null, window);
    snapshot["secondary"] = secondary.map_or(serde_json::Value::Null, window);
}

fn answer(primary: Reading, secondary: Option<Reading>) -> String {
    let mut line: serde_json::Value = serde_json::from_str(WEEKLY_ONLY).expect("fixture");
    let result = &mut line["result"];
    for snapshot in ["/rateLimits", "/rateLimitsByLimitId/codex"] {
        let snapshot = result.pointer_mut(snapshot).expect("snapshot");
        put_windows(snapshot, Some(primary), secondary);
    }
    line.to_string()
}

/// An `account/rateLimits/updated` notification, which can leave out windows that still apply.
fn update(primary: Option<Reading>, secondary: Option<Reading>) -> String {
    let mut line: serde_json::Value = serde_json::from_str(UPDATED).expect("fixture");
    put_windows(&mut line["params"]["rateLimits"], primary, secondary);
    line.to_string()
}

/// Runs a session that gets `line` from Codex on `account`, with both accounts in the pool, and returns what the host
/// saw of it.
fn session_on(sandbox: &Sandbox, account: &str, line: String) -> serde_json::Value {
    let lines = app_server_prints(sandbox, account, &[line]);
    let seen = lines.iter().find(|line| line.contains("rateLimits"));
    serde_json::from_str(seen.expect("a usage line")).expect("json")
}

fn app_server_prints(sandbox: &Sandbox, account: &str, lines: &[String]) -> Vec<String> {
    sandbox.set_script(account, lines);
    let config = fs::read_to_string(&sandbox.config).expect("config");
    sandbox.write_raw_config(&format!(
        "{config}[codex.accounts.{account}]\npriority = -1\n"
    ));
    let seen = run_app_server(sandbox, &[]);
    sandbox.write_raw_config(&config);
    seen
}

fn next_start(sandbox: &Sandbox) -> String {
    let output = sandbox
        .wrapper(&[])
        .args(["codex", "exec", "hi"])
        .output()
        .expect("run wrapper");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let first = stdout.lines().next().unwrap_or_default();
    first.strip_prefix("acct=").unwrap_or_default().to_owned()
}

/// A's week resets first. It would take the next start if it had room.
fn early_reset(used: f64, age: i64) -> Sandbox {
    let sandbox = sandbox("early-reset");
    let now = harness_switch::clock::now();
    let reset = now + 3 * DAY;
    let block = (used == 1.0).then_some(reset);
    sandbox.seed("acctA", &[("primary", used, reset)], block);
    sandbox.seed("acctB", &[("primary", 0.50, now + 6 * DAY)], None);
    sandbox
        .store()
        .checked(&AccountId::new("acctA"), now - age)
        .expect("date the reading");
    fs::write(
        sandbox.fake_dir.join("acctA.limits"),
        answer((0, WEEK, 4 * DAY), None),
    )
    .expect("new week");
    sandbox
}

#[test]
fn the_next_start_uses_a_week_that_reset_early() {
    let sandbox = early_reset(0.96, 700);
    assert_eq!(next_start(&sandbox), "acctA");
    assert_eq!(sandbox.usage_of("acctA").windows["primary"].used, 0.0);
}

#[test]
fn signing_back_in_with_a_full_reading_clears_an_old_model_refusal() {
    let sandbox = early_reset(0.96, 700);
    let account = AccountId::new("acctA");
    let then = harness_switch::clock::now() - 700;
    let store = sandbox.store();
    store
        .refuse_model(&account, "gpt-a", then)
        .expect("refusal");
    store.sign_out(&account, then).expect("sign out");

    let output = sandbox
        .wrapper(&[])
        .args(["codex", "exec", "--model", "gpt-a", "hi"])
        .output()
        .expect("run wrapper");
    assert!(String::from_utf8_lossy(&output.stdout).starts_with("acct=acctA"));
    assert_eq!(sandbox.usage_of("acctA").windows["primary"].used, 0.0);
}

#[test]
fn a_failed_usage_read_keeps_the_old_week_and_waits_before_asking_again() {
    for reply in [
        r#"{"error":{"code":-32601,"message":"Method not found"}}"#,
        r#"{"result":{"rateLimits":{}}}"#,
    ] {
        let sandbox = early_reset(0.96, 700);
        fs::write(sandbox.fake_dir.join("acctA.limits"), reply).expect("usage answer");
        let before = sandbox.usage_of("acctA").windows;
        for _ in 0..2 {
            assert_eq!(next_start(&sandbox), "acctB");
            assert_eq!(sandbox.usage_of("acctA").windows, before);
        }
        let requests = sandbox.fake_note("acctA.stdin");
        assert_eq!(requests.matches("account/rateLimits/read").count(), 1);
    }
}

/// Codex tells the sign-in from its own files, and has to ask its service for the usage.
#[test]
fn a_usage_answer_that_never_comes_still_brings_an_account_back_that_signed_in_again() {
    let sandbox = early_reset(0.96, 700);
    let then = harness_switch::clock::now() - 700;
    let store = sandbox.store();
    store
        .sign_out(&AccountId::new("acctA"), then)
        .expect("sign out");
    fs::write(sandbox.fake_dir.join("acctA.no-limits"), "").expect("no usage answer");
    assert_eq!(next_start(&sandbox), "acctB");
    let usage = sandbox.usage_of("acctA");
    assert_eq!(usage.signed_out_at, None);
    assert_eq!(usage.windows["primary"].used, 0.96);
}

/// Runs `args`, whose check of acctA has its answer before `meanwhile` and hands it over after that.
fn with_a_slow_answer(sandbox: &Sandbox, args: &[&str], meanwhile: impl FnOnce()) -> String {
    let hold = sandbox.fake_dir.join("acctA.hold");
    fs::write(&hold, "").expect("hold the check");
    let mut command = sandbox.wrapper(&[]);
    command.args(args);
    command.stdin(Stdio::null()).stdout(Stdio::piped());
    let run = Running(command.spawn().expect("run"));
    crate::home_account::wait_until("the check", || !sandbox.fake_note("acctA.held").is_empty());
    meanwhile();
    fs::remove_file(&hold).expect("release the check");
    String::from_utf8_lossy(&run.output().stdout).into_owned()
}

/// The account that a start uses when acctA answers its check only after `meanwhile`.
fn start_with_a_slow_answer(sandbox: &Sandbox, meanwhile: impl FnOnce()) -> String {
    let stdout = with_a_slow_answer(sandbox, &["codex", "exec", "hi"], meanwhile);
    let first = stdout.lines().next().unwrap_or_default();
    first.strip_prefix("acct=").unwrap_or_default().to_owned()
}

/// As when a session finds the sign-in revoked while the check of another start still waits for its answer.
#[test]
fn a_check_from_before_a_sign_out_does_not_bring_the_account_back() {
    let sandbox = early_reset(0.96, 700);
    let now = harness_switch::clock::now();
    let served = start_with_a_slow_answer(&sandbox, || {
        let store = sandbox.store();
        store
            .sign_out(&AccountId::new("acctA"), now)
            .expect("sign out");
    });
    assert_eq!(served, "acctB");
    let usage = sandbox.usage_of("acctA");
    assert_eq!(usage.signed_out_at, Some(now));
    assert_eq!(usage.windows["primary"].used, 0.96);
}

/// The account counted as signed in before the login, so only the login itself shows that the answer is an old one.
#[test]
fn a_check_from_before_a_repeated_login_does_not_take_the_account_out() {
    let sandbox = early_reset(0.96, 700);
    sandbox.set_behavior("acctA", "signed-out");
    let served = start_with_a_slow_answer(&sandbox, || {
        sandbox.set_behavior("acctA", "ok");
        let mut login = sandbox.wrapper(&[]);
        login.args(["account", "add", "codex", "acctA"]);
        assert!(login.output().expect("log in").status.success());
    });
    assert_eq!(served, "acctA", "it asked again and heard of the new week");
    let usage = sandbox.usage_of("acctA");
    assert_eq!(usage.signed_out_at, None);
    assert_eq!(usage.windows["primary"].used, 0.0);
}

/// acctA counts as signed in, `give_up` ends a new login that has taken that sign-in away, and only then the answer from
/// before all that comes in.
fn a_login_given_up_outdates_the_check(give_up: impl FnOnce(&Sandbox, Command)) {
    let sandbox = early_reset(0.96, 700);
    with_a_slow_answer(&sandbox, &["status", "codex", "--json"], || {
        let mut login = sandbox.wrapper(&[]);
        login.args(["account", "add", "codex", "acctA"]);
        give_up(&sandbox, login);
        sandbox.set_behavior("acctA", "signed-out");
    });
    assert_eq!(next_start(&sandbox), "acctB");
    assert!(sandbox.usage_of("acctA").signed_out_at.is_some());
}

#[test]
fn a_check_from_before_a_login_that_failed_does_not_count() {
    a_login_given_up_outdates_the_check(|_, mut login| {
        let ended = login.env("FAKE_LOGIN_EXIT", "1").status();
        assert_eq!(ended.expect("log in").code(), Some(1));
    });
}

/// The same, when the check is the one of a start, which has not picked yet.
#[test]
fn a_start_asks_again_after_a_login_that_failed_during_its_check() {
    let sandbox = early_reset(0.96, 700);
    let served = start_with_a_slow_answer(&sandbox, || {
        let mut login = sandbox.wrapper(&[]);
        login.args(["account", "add", "codex", "acctA"]);
        let ended = login.env("FAKE_LOGIN_EXIT", "1").status();
        assert_eq!(ended.expect("log in").code(), Some(1));
        sandbox.set_behavior("acctA", "signed-out");
    });
    assert_eq!(served, "acctB");
    assert!(sandbox.usage_of("acctA").signed_out_at.is_some());
}

/// acctA's check has its answer, a new login of it fails, the answer comes in, and the next check cannot tell anything. What
/// was on record holds then, unless the answer takes acctA out.
#[test]
fn a_check_from_before_a_login_that_failed_brings_no_account_back_when_the_next_one_cannot_tell() {
    for (used, was_out, answer, is_out) in [
        (0.96, false, "ok", false),
        (0.02, true, "ok", true),
        (0.02, false, "signed-out", true),
    ] {
        let sandbox = early_reset(used, 700);
        if was_out {
            let then = harness_switch::clock::now() - 700;
            let store = sandbox.store();
            let account = AccountId::new("acctA");
            store.sign_out(&account, then).expect("sign out");
        }
        sandbox.set_behavior("acctA", answer);
        with_a_slow_answer(&sandbox, &["status", "codex", "--json"], || {
            let mut login = sandbox.wrapper(&[]);
            login.args(["account", "add", "codex", "acctA"]);
            let ended = login.env("FAKE_LOGIN_EXIT", "1").status();
            assert_eq!(ended.expect("log in").code(), Some(1));
            sandbox.set_behavior("acctA", "broken");
        });
        for start in 1..=2 {
            assert_eq!(next_start(&sandbox), "acctB", "{answer}, start {start}");
        }
        let usage = sandbox.usage_of("acctA");
        assert_eq!(usage.windows["primary"].used, used, "{answer}");
        assert_eq!(usage.signed_out_at.is_some(), is_out, "{answer}");
    }
}

/// Ctrl-C at a terminal goes to the login and to harness-switch.
#[cfg(unix)]
#[test]
fn a_check_from_before_a_login_that_ctrl_c_ended_does_not_count() {
    use std::os::unix::process::CommandExt;
    a_login_given_up_outdates_the_check(|sandbox, mut login| {
        login.env("FAKE_LOGIN_OPEN", "1").process_group(0);
        let mut login = Running(login.spawn().expect("log in"));
        crate::home_account::wait_until("the login", || !sandbox.fake_note("login.txt").is_empty());
        let group = nix::unistd::Pid::from_raw(i32::try_from(login.id()).expect("pid"));
        nix::sys::signal::killpg(group, nix::sys::signal::Signal::SIGINT).expect("Ctrl-C");
        assert!(!login.wait().expect("wait").success());
    });
}

#[test]
fn a_check_from_before_a_newer_reading_does_not_take_the_account_out() {
    let sandbox = early_reset(0.96, 700);
    sandbox.set_behavior("acctA", "signed-out");
    let reset = harness_switch::clock::now() + 4 * DAY;
    let served = start_with_a_slow_answer(&sandbox, || {
        sandbox.seed("acctA", &[("primary", 0.0, reset)], None);
    });
    assert_eq!(served, "acctA");
    let usage = sandbox.usage_of("acctA");
    assert_eq!(usage.signed_out_at, None);
    assert_eq!(usage.windows["primary"].used, 0.0);
}

/// A check that failed learned nothing, so the answer of the other one still counts.
#[test]
fn a_check_that_finds_no_sign_in_counts_after_another_check_failed_meanwhile() {
    let sandbox = early_reset(0.01, 700);
    sandbox.set_behavior("acctA", "signed-out");
    let served = start_with_a_slow_answer(&sandbox, || {
        sandbox.set_behavior("acctA", "broken");
        let mut status = sandbox.wrapper(&[]);
        status.args(["status", "codex", "--json"]);
        assert!(status.output().expect("run status").status.success());
        sandbox.set_behavior("acctA", "signed-out");
    });
    assert_eq!(served, "acctB");
    assert!(sandbox.usage_of("acctA").signed_out_at.is_some());
    assert_eq!(next_start(&sandbox), "acctB");
}

/// The status asked before the account lost its sign-in and the start after it. The older answer comes in first.
#[test]
fn a_check_that_finds_no_sign_in_counts_after_the_answer_of_an_older_check() {
    let sandbox = early_reset(0.96, 700);
    let (hold, slow) = (
        sandbox.fake_dir.join("acctA.hold"),
        sandbox.fake_dir.join("acctA.slow"),
    );
    let run = |args: &[&str]| {
        let mut command = sandbox.wrapper(&[]);
        command.args(args).stdin(Stdio::null());
        Running(command.stdout(Stdio::piped()).spawn().expect("run"))
    };
    let noted = |file: &str| {
        crate::home_account::wait_until("the check", || !sandbox.fake_note(file).is_empty());
    };
    fs::write(&hold, "").expect("hold the older check");
    let older = run(&["status", "codex", "--json"]);
    noted("acctA.held");
    sandbox.set_behavior("acctA", "signed-out");
    fs::write(&slow, "").expect("hold the newer check");
    let start = run(&["codex", "exec", "hi"]);
    noted("acctA.starting");

    fs::remove_file(&hold).expect("release the older check");
    assert!(older.output().status.success());
    assert_eq!(sandbox.usage_of("acctA").windows["primary"].used, 0.0);
    fs::remove_file(&slow).expect("release the newer check");
    let output = start.output();
    assert!(String::from_utf8_lossy(&output.stdout).starts_with("acct=acctB"));
    assert!(sandbox.usage_of("acctA").signed_out_at.is_some());
    assert_eq!(next_start(&sandbox), "acctB");
}

/// A session that failed for an unknown reason shows no sign-in, so it does not outdate the answer.
#[test]
fn a_check_that_finds_no_sign_in_counts_after_a_session_failed_meanwhile() {
    let sandbox = early_reset(0.50, 700);
    sandbox.set_behavior("acctA", "signed-out");
    let served = start_with_a_slow_answer(&sandbox, || {
        let now = harness_switch::clock::now();
        let store = sandbox.store();
        store.doubt(&AccountId::new("acctA"), now).expect("doubt");
    });
    assert_eq!(served, "acctB");
    assert!(sandbox.usage_of("acctA").signed_out_at.is_some());
}

#[test]
fn a_start_does_not_ask_codex_for_a_recent_reading() {
    let sandbox = early_reset(0.96, 300);
    assert_eq!(next_start(&sandbox), "acctB");
    assert!(sandbox.fake_note("acctA.stdin").is_empty());
    assert!(sandbox.fake_note("acctB.stdin").is_empty());
}

#[test]
fn a_usage_check_needs_a_chatgpt_account_to_replace_its_reading() {
    for behavior in ["offline", "api-key", "signed-out"] {
        let sandbox = early_reset(0.96, 700);
        if behavior == "api-key" {
            fs::write(sandbox.fake_dir.join("acctA.api-key"), "").expect("API key");
        } else {
            sandbox.set_behavior("acctA", behavior);
        }
        assert_eq!(next_start(&sandbox), "acctB", "{behavior}");
        let usage = sandbox.usage_of("acctA");
        assert_eq!(usage.windows["primary"].used, 0.96, "{behavior}");
        assert_eq!(usage.signed_out_at.is_some(), behavior == "signed-out");
    }
}

#[test]
fn a_blocked_account_returns_only_when_codex_reports_room_again() {
    let sandbox = early_reset(1.0, 700);
    assert_eq!(next_start(&sandbox), "acctA");
    assert_eq!(sandbox.usage_of("acctA").blocked_until, None);

    let sandbox = early_reset(1.0, 700);
    let mut reply: serde_json::Value =
        serde_json::from_str(&answer((100, WEEK, 3 * DAY), None)).expect("reading");
    reply["result"]["ordinaryUsageAllowed"] = false.into();
    fs::write(sandbox.fake_dir.join("acctA.limits"), reply.to_string()).expect("usage answer");
    assert_eq!(next_start(&sandbox), "acctB");
    let usage = sandbox.usage_of("acctA");
    assert_eq!(
        usage.blocked_until,
        Some(usage.windows["primary"].resets_at)
    );
}

/// No full window says how long such a limit lasts. The block that is on record does.
#[test]
fn an_account_that_codex_says_cannot_be_used_keeps_a_longer_block() {
    let mut reply: serde_json::Value =
        serde_json::from_str(&answer((2, WEEK, 4 * DAY), None)).expect("reading");
    reply["result"]["ordinaryUsageAllowed"] = false.into();
    let with_room = reply.to_string();
    put_windows(&mut reply["result"]["rateLimits"], None, None);
    for denied in [with_room, reply.to_string()] {
        let sandbox = early_reset(0.50, 700);
        let until = harness_switch::clock::now() + 3 * DAY;
        sandbox.seed("acctA", &[("primary", 0.50, until)], Some(until));
        let then = harness_switch::clock::now() - 700;
        let store = sandbox.store();
        store
            .checked(&AccountId::new("acctA"), then)
            .expect("date the reading");
        fs::write(sandbox.fake_dir.join("acctA.limits"), &denied).expect("usage answer");
        assert_eq!(next_start(&sandbox), "acctB", "{denied}");
        let block = sandbox.usage_of("acctA").blocked_until;
        assert_eq!(block, Some(until), "{denied}");
    }
}

/// `ordinaryUsageAllowed` is Codex's word on whether the account can be used, whatever its windows show. Only null is unknown.
#[test]
fn an_account_that_codex_says_cannot_be_used_takes_no_start() {
    let room = answer((2, WEEK, 4 * DAY), None);
    let mut bare: serde_json::Value = serde_json::from_str(&room).expect("reading");
    put_windows(&mut bare["result"]["rateLimits"], None, None);
    let bare = bare.to_string();
    let reached = r#""rate_limit_reached""#;
    for (reading, allowed, limit, expected) in [
        (&room, "false", "null", "acctB"),
        (&bare, "false", "null", "acctB"),
        (&bare, "null", reached, "acctB"),
        (&room, "null", "null", "acctA"),
        (&bare, "null", "null", "acctA"),
        (&room, "true", "null", "acctA"),
    ] {
        let sandbox = early_reset(0.50, 700);
        let reply = reading
            .replace(
                r#""ordinaryUsageAllowed":true"#,
                &format!(r#""ordinaryUsageAllowed":{allowed}"#),
            )
            .replace(
                r#""rateLimitReachedType":null"#,
                &format!(r#""rateLimitReachedType":{limit}"#),
            );
        fs::write(sandbox.fake_dir.join("acctA.limits"), &reply).expect("usage answer");
        for _ in 0..2 {
            assert_eq!(next_start(&sandbox), expected, "{reply}");
        }
        let is_out = sandbox.usage_of("acctA").blocked_until.is_some();
        assert_eq!(is_out, expected == "acctB", "{reply}");
    }
}

#[test]
fn with_one_account_only_status_asks_codex_for_usage() {
    let sandbox = early_reset(0.96, 700);
    sandbox.write_config(&["acctA"]);
    assert_eq!(next_start(&sandbox), "acctA");
    assert!(sandbox.fake_note("acctA.stdin").is_empty());

    let output = sandbox
        .wrapper(&[])
        .args(["status", "codex", "--json"])
        .output()
        .expect("run status");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).expect("status JSON");
    let account = &json["clis"][0]["accounts"][0];
    assert_eq!(account["windows"][0]["used_percent"], 0.0);
}

const STATUS: [&str; 3] = ["status", "codex", "--json"];
const REFRESH_USAGE: [&str; 5] = ["status", "codex", "--json", "--refresh-usage", "acctA"];

fn reported_codex_window(stdout: &[u8]) -> serde_json::Value {
    let json: serde_json::Value = serde_json::from_slice(stdout).expect("status JSON");
    json["clis"][0]["accounts"]
        .as_array()
        .expect("accounts")
        .iter()
        .find(|account| account["account"] == "acctA")
        .expect("account")["windows"][0]
        .clone()
}

fn status_window(sandbox: &Sandbox, args: &[&str]) -> serde_json::Value {
    let output = sandbox.wrapper(&[]).args(args).output().expect("status");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    reported_codex_window(&output.stdout)
}

fn overlapping_status_checks(first: &[&str], second: &[&str]) {
    let sandbox = sandbox("overlapping-status");
    let store = sandbox.store();
    let then = harness_switch::clock::now() - 700;
    fs::write(
        store.file(&AccountId::new("acctA")),
        legacy_codex_usage(then).to_string(),
    )
    .expect("stale account with an undated window");
    fs::write(
        sandbox.fake_dir.join("acctA.limits"),
        answer((0, WEEK, 4 * DAY), None),
    )
    .expect("fake usage answer");
    store
        .list_again(&AccountId::new("acctB"))
        .expect("due model list");
    let hold = sandbox.fake_dir.join("acctA.limits.hold");
    fs::write(&hold, "").expect("hold the usage reply");
    let run = Running(
        sandbox
            .wrapper(&[])
            .args(first)
            .env("FAKE_HOLD_RATE_LIMITS", "1")
            .stdout(Stdio::piped())
            .spawn()
            .expect("first status"),
    );
    wait_for_note(&sandbox, "acctA.limits.held");

    let cached = status_window(&sandbox, second);
    let requests = sandbox.fake_note("acctA.stdin");
    fs::remove_file(hold).expect("release the usage reply");
    let output = run.output();
    assert!(output.status.success());

    assert_eq!(requests.matches("account/rateLimits/read").count(), 1);
    assert_eq!(cached["used_percent"], 96.0);
    let refreshed = reported_codex_window(&output.stdout);
    assert_eq!(refreshed["used_percent"], 0.0);
    assert!(refreshed["observed_at"].is_number());
    for account in ["acctA", "acctB"] {
        assert_eq!(
            sandbox
                .fake_note(&format!("{account}.lists"))
                .lines()
                .count(),
            1
        );
    }
}

#[test]
fn ordinary_status_skips_a_codex_usage_read_held_by_explicit_status() {
    overlapping_status_checks(&REFRESH_USAGE, &STATUS);
}

#[test]
fn explicit_status_skips_a_codex_usage_read_held_by_ordinary_status() {
    overlapping_status_checks(&STATUS, &REFRESH_USAGE);
}

fn legacy_codex_usage(now: i64) -> serde_json::Value {
    serde_json::json!({
        "updated_at": now,
        "windows": {"primary": {"used": 0.96, "resets_at": now + 3 * DAY, "minutes": WEEK}}
    })
}

#[test]
fn status_can_refresh_a_codex_account_with_a_dash_prefixed_name() {
    for (name, args) in [
        ("-work", &["--refresh-usage", "-work"][..]),
        ("--json", &["--refresh-usage=--json"][..]),
        ("--help", &["--refresh-usage=--help"][..]),
    ] {
        let sandbox = Sandbox::for_cli("refresh-dash-account", "codex");
        sandbox.write_config(&[name]);
        let now = harness_switch::clock::now();
        fs::write(
            sandbox.store().file(&AccountId::new(name)),
            legacy_codex_usage(now).to_string(),
        )
        .expect("legacy fake cache");
        fs::write(
            sandbox.fake_dir.join(format!("{name}.limits")),
            answer((25, WEEK, 4 * DAY), None),
        )
        .expect("fake usage answer");

        let output = sandbox
            .wrapper(&[])
            .args(STATUS)
            .args(args)
            .output()
            .expect("refresh usage status");
        assert!(output.status.success(), "{name}");
        let report: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("status JSON");
        let account = &report["clis"][0]["accounts"][0];
        assert_eq!(account["account"], name);
        assert_eq!(account["windows"][0]["used_percent"], 25.0);
        assert!(account["windows"][0]["observed_at"].is_number());
    }
}

#[test]
fn status_refreshes_a_long_codex_account_name() {
    let name = "a".repeat(240);
    let sandbox = Sandbox::for_cli("refresh-long-account", "codex");
    sandbox.write_config(&[&name]);
    let cache = sandbox.store().file(&AccountId::new(&name));
    fs::write(
        sandbox.fake_dir.join(format!("{name}.limits")),
        answer((25, WEEK, 4 * DAY), None),
    )
    .expect("fake usage answer");

    for args in [
        STATUS.as_slice(),
        &["status", "codex", "--json", "--refresh-usage", &name],
    ] {
        fs::write(
            &cache,
            legacy_codex_usage(harness_switch::clock::now() - 700).to_string(),
        )
        .expect("stale fake cache");
        let output = sandbox.wrapper(&[]).args(args).output().expect("status");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("status JSON");
        let account = &report["clis"][0]["accounts"][0];
        assert_eq!(account["account"], name);
        assert_eq!(account["windows"][0]["used_percent"], 25.0);
    }
}

#[test]
fn status_retries_when_the_usage_attempt_marker_is_in_the_future() {
    let sandbox = sandbox("refresh-clock-correction");
    let file = sandbox.store().file(&AccountId::new("acctA"));
    let legacy = legacy_codex_usage(harness_switch::clock::now()).to_string();
    fs::write(&file, &legacy).expect("legacy fake cache");
    fs::write(
        sandbox.fake_dir.join("acctA.limits"),
        answer((25, WEEK, 4 * DAY), None),
    )
    .expect("fake usage answer");
    assert_eq!(
        status_window(&sandbox, &REFRESH_USAGE)["used_percent"],
        25.0
    );
    fs::write(&file, &legacy).expect("new stale window after the clock correction");
    let marker = file.with_file_name("usage-refresh").join("acctA");
    fs::OpenOptions::new()
        .write(true)
        .open(marker)
        .expect("attempt marker")
        .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(3600))
        .expect("future timestamp");
    assert_eq!(
        status_window(&sandbox, &REFRESH_USAGE)["used_percent"],
        25.0
    );
}

#[test]
fn status_refreshes_an_undated_window_after_codex_signs_in_again() {
    let sandbox = sandbox("refresh-signed-in-again");
    let store = sandbox.store();
    let account = AccountId::new("acctA");
    let now = harness_switch::clock::now();
    fs::write(store.file(&account), legacy_codex_usage(now).to_string())
        .expect("legacy fake cache");
    store.sign_in(&account, now).expect("record the sign-in");
    assert_eq!(store.load(&account).updated_at, 0);
    fs::write(
        sandbox.fake_dir.join("acctA.limits"),
        answer((25, WEEK, 4 * DAY), None),
    )
    .expect("fake usage answer");
    assert_eq!(
        status_window(&sandbox, &REFRESH_USAGE)["used_percent"],
        25.0
    );
}

#[test]
fn status_can_refresh_a_legacy_codex_window_despite_recent_account_activity() {
    let sandbox = sandbox("refresh-legacy-window");
    let now = harness_switch::clock::now();
    let file = sandbox.store().file(&AccountId::new("acctA"));
    let legacy = legacy_codex_usage(now).to_string();
    fs::write(&file, &legacy).expect("legacy fake cache");
    fs::write(
        sandbox.fake_dir.join("acctA.limits"),
        answer((25, WEEK, 4 * DAY), None),
    )
    .expect("fake usage answer");
    let probes = || {
        sandbox
            .fake_note("acctA.stdin")
            .matches("account/rateLimits/read")
            .count()
    };

    let ordinary = status_window(&sandbox, &["status", "codex", "--json"]);
    assert_eq!(ordinary["used_percent"], 96.0);
    assert!(ordinary.get("observed_at").is_none());
    assert_eq!(probes(), 0);

    let checked = with_a_slow_answer(&sandbox, &REFRESH_USAGE, || {
        let concurrent = status_window(&sandbox, &REFRESH_USAGE);
        assert_eq!(concurrent, ordinary);
        assert_eq!(sandbox.fake_note("acctA.checks").lines().count(), 1);
    });
    let refreshed = reported_codex_window(checked.as_bytes());
    assert_eq!(refreshed["used_percent"], 25.0);
    let at = refreshed["observed_at"].as_i64().expect("observed window");
    assert!((now..=harness_switch::clock::now()).contains(&at));
    let saved: serde_json::Value =
        serde_json::from_slice(&fs::read(&file).expect("cache")).expect("usage JSON");
    assert_eq!(saved["windows"]["primary"]["observed_at"], at);
    fs::write(&file, legacy).expect("simulated legacy writer");
    assert_eq!(status_window(&sandbox, &REFRESH_USAGE), ordinary);
    assert_eq!(probes(), 1);
    assert!(sandbox.fake_note("acctB.stdin").is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn an_interrupted_codex_window_refresh_still_paces_the_next_status() {
    let sandbox = sandbox("refresh-interrupted");
    let now = harness_switch::clock::now();
    let file = sandbox.store().file(&AccountId::new("acctA"));
    fs::write(file, legacy_codex_usage(now).to_string()).expect("legacy fake cache");
    fs::write(sandbox.fake_dir.join("acctA.hold"), "").expect("hold the check");
    let mut refresh = Running(
        sandbox
            .wrapper(&[])
            .args(REFRESH_USAGE)
            .stdout(Stdio::null())
            .spawn()
            .expect("status"),
    );
    crate::home_account::wait_until("the check", || !sandbox.fake_note("acctA.held").is_empty());
    refresh.0.kill().expect("interrupt status");
    assert!(!refresh.0.wait().expect("wait for status").success());
    assert!(sandbox.stops_working("acctA"));

    let reported = status_window(&sandbox, &REFRESH_USAGE);
    assert!(reported.get("observed_at").is_none());
    assert_eq!(reported["used_percent"], 96.0);
    assert_eq!(sandbox.fake_note("acctA.checks").lines().count(), 1);
}

#[test]
fn a_codex_window_refresh_obeys_window_age_and_account_holds() {
    use serde_json::json;

    for (field, value) in [
        ("updated_at", json!(0)),
        ("disabled_by_user", json!(true)),
        ("disabled_at", json!(1)),
        ("signed_out_at", json!(1)),
        ("blocked_until", json!(FAR_RESET)),
        ("unpaid", json!({"wait": 3600, "until": FAR_RESET})),
    ] {
        let sandbox = sandbox("refresh-held-account");
        let mut usage = legacy_codex_usage(harness_switch::clock::now());
        usage[field] = value;
        fs::write(
            sandbox.store().file(&AccountId::new("acctA")),
            usage.to_string(),
        )
        .expect("usage");
        assert_eq!(
            status_window(&sandbox, &REFRESH_USAGE)["used_percent"],
            96.0,
            "{field}"
        );
        assert!(sandbox.fake_note("acctA.stdin").is_empty(), "{field}");
    }

    for option in ["cordon = true", "ends_at = 2000-01-01"] {
        let sandbox = sandbox("refresh-account-option");
        let config = fs::read_to_string(&sandbox.config).expect("config");
        sandbox.write_raw_config(&format!("{config}\n[codex.accounts.acctA]\n{option}\n"));
        let file = sandbox.store().file(&AccountId::new("acctA"));
        let usage = legacy_codex_usage(harness_switch::clock::now());
        fs::write(file, usage.to_string()).expect("usage");
        assert_eq!(
            status_window(&sandbox, &REFRESH_USAGE)["used_percent"],
            96.0,
            "{option}"
        );
        assert!(sandbox.fake_note("acctA.stdin").is_empty(), "{option}");
    }

    let sandbox = sandbox("refresh-by-window-age");
    let now = harness_switch::clock::now();
    let mut usage = legacy_codex_usage(now);
    let file = sandbox.store().file(&AccountId::new("acctA"));
    usage["windows"]["primary"]["observed_at"] = json!(now);
    fs::write(&file, usage.to_string()).expect("fresh window");
    assert_eq!(status_window(&sandbox, &REFRESH_USAGE)["observed_at"], now);
    assert!(sandbox.fake_note("acctA.stdin").is_empty());

    usage["windows"]["primary"]["observed_at"] = json!(now - 700);
    fs::write(&file, usage.to_string()).expect("stale window");
    fs::write(sandbox.fake_dir.join("acctA.api-key"), "").expect("non-chatgpt answer");
    assert_eq!(
        status_window(&sandbox, &REFRESH_USAGE)["observed_at"],
        now - 700
    );
    let asked = sandbox.fake_note("acctA.stdin");
    assert!(asked.contains("account/rateLimits/read"));
    assert_eq!(
        status_window(&sandbox, &REFRESH_USAGE)["observed_at"],
        now - 700
    );
    assert_eq!(sandbox.fake_note("acctA.stdin"), asked);
}

#[test]
fn a_start_on_the_only_account_notices_that_it_signed_in_again() {
    let sandbox = early_reset(0.96, 700);
    sandbox.write_config(&["acctA"]);
    let then = harness_switch::clock::now() - 700;
    let store = sandbox.store();
    store
        .sign_out(&AccountId::new("acctA"), then)
        .expect("sign out");
    assert_eq!(next_start(&sandbox), "acctA");
    assert_eq!(sandbox.usage_of("acctA").signed_out_at, None);
}

#[test]
fn the_length_codex_reports_decides_which_window_is_the_deadline() {
    for (why, a, b, expected) in [
        (
            "the week that resets first is spent first",
            ((10, WEEK, 6 * DAY), None),
            ((50, WEEK, DAY), None),
            "acctB",
        ),
        (
            "a well-used week is still spent before it resets",
            ((90, WEEK, DAY), None),
            ((50, WEEK, 6 * DAY), None),
            "acctA",
        ),
        (
            "a week counts the same in either place",
            ((10, FIVE_HOURS, HOUR), Some((10, WEEK, 6 * DAY))),
            ((50, WEEK, DAY), None),
            "acctB",
        ),
        (
            "a nearly full 5-hour window sends a new session elsewhere",
            ((97, FIVE_HOURS, HOUR), Some((10, WEEK, DAY))),
            ((50, WEEK, 6 * DAY), None),
            "acctB",
        ),
        (
            "a free plan's 30 days are lost at their reset too",
            ((90, THIRTY_DAYS, DAY), None),
            ((10, WEEK, 6 * DAY), None),
            "acctA",
        ),
    ] {
        let sandbox = sandbox("window-length");
        session_on(&sandbox, "acctA", answer(a.0, a.1));
        session_on(&sandbox, "acctB", answer(b.0, b.1));
        assert_eq!(next_start(&sandbox), expected, "{why}");
    }
}

#[test]
fn a_week_that_is_95_percent_used_takes_no_new_session_but_keeps_the_ones_it_has() {
    for (used, new) in [(94, "acctA"), (95, "acctB")] {
        let sandbox = sandbox("nearly-used-up");
        assert_eq!(account_of(&sandbox, &["exec", "--json", "hi"]), "acctA");
        session_on(&sandbox, "acctB", answer((50, WEEK, 6 * DAY), None));
        session_on(&sandbox, "acctA", answer((used, WEEK, DAY), None));
        assert_eq!(account_of(&sandbox, &["exec", "new work"]), new, "{used}%");
        let resume = ["exec", "resume", THREAD, "more"];
        assert_eq!(account_of(&sandbox, &resume), "acctA", "{used}%");
    }
}

#[test]
fn status_shows_a_week_reported_alone_as_the_deadline_and_not_as_a_short_window() {
    let sandbox = sandbox("weekly-status");
    session_on(&sandbox, "acctA", answer((10, WEEK, 6 * DAY), None));
    let output = sandbox
        .wrapper(&[])
        .args(["status", "codex", "--json"])
        .output()
        .expect("run status");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).expect("status JSON");
    let account = &json["clis"][0]["accounts"][0];
    assert_eq!(account["windows"][0]["name"], "primary");
    assert_eq!(account["deadline"], account["windows"][0]["resets_at"]);
    assert_eq!(account["priming"]["short_window"], "unknown");
}

fn write_record_without_lengths(sandbox: &Sandbox, account: &str, used: f64, resets_in: i64) {
    let now = harness_switch::clock::now();
    let file = sandbox
        .store()
        .file(&harness_switch::usage::AccountId::new(account));
    fs::create_dir_all(file.parent().expect("state folder")).expect("state folder");
    let resets_at = now + resets_in;
    fs::write(
        file,
        format!(
            r#"{{"windows":{{"primary":{{"used":{used},"resets_at":{resets_at}}}}},"blocked_until":null,"updated_at":{now}}}"#
        ),
    )
    .expect("record");
}

#[test]
fn a_record_from_before_lengths_were_kept_counts_as_a_week_when_five_hours_cannot_hold_it() {
    let sandbox = sandbox("old-record");
    write_record_without_lengths(&sandbox, "acctA", 0.1, 6 * DAY);
    write_record_without_lengths(&sandbox, "acctB", 0.5, DAY);
    assert_eq!(next_start(&sandbox), "acctB");
    session_on(&sandbox, "acctA", answer((10, WEEK, 6 * DAY), None));
    assert_eq!(
        next_start(&sandbox),
        "acctB",
        "a new reading of one account does not push the other one back"
    );
}

#[test]
fn the_next_reading_corrects_a_record_from_before_lengths_were_kept() {
    let sandbox = sandbox("old-record-corrected");
    write_record_without_lengths(&sandbox, "acctA", 0.9, 2 * HOUR);
    write_record_without_lengths(&sandbox, "acctB", 0.5, 6 * DAY);
    assert_eq!(
        next_start(&sandbox),
        "acctB",
        "two hours fit in a 5-hour window"
    );
    session_on(&sandbox, "acctA", answer((90, WEEK, 2 * HOUR), None));
    assert_eq!(next_start(&sandbox), "acctA");
}

#[test]
fn a_week_that_codex_reports_in_another_place_replaces_the_earlier_reading() {
    let sandbox = sandbox("window-moved");
    let both = answer((10, FIVE_HOURS, HOUR), Some((60, WEEK, DAY)));
    session_on(&sandbox, "acctA", both);
    session_on(&sandbox, "acctA", answer((10, WEEK, 6 * DAY), None));
    session_on(&sandbox, "acctB", answer((50, WEEK, 3 * DAY), None));
    assert_eq!(next_start(&sandbox), "acctB");
}

#[test]
fn the_pool_averages_windows_of_one_length_wherever_codex_puts_them() {
    let sandbox = sandbox("pool-by-length");
    let both = || answer((80, FIVE_HOURS, HOUR), Some((20, WEEK, 3 * DAY)));
    session_on(&sandbox, "acctB", both());
    let seen = session_on(&sandbox, "acctA", answer((40, WEEK, 6 * DAY), None));
    let week = &sandbox.usage_of("acctB").windows["secondary"];
    for snapshot in ["/rateLimits", "/rateLimitsByLimitId/codex"] {
        let snapshot = seen["result"].pointer(snapshot).expect("snapshot");
        assert_eq!(
            snapshot["primary"],
            serde_json::json!({
                "usedPercent": 30,
                "windowDurationMins": WEEK,
                "resetsAt": week.resets_at,
            })
        );
        assert_eq!(snapshot["secondary"], serde_json::Value::Null);
    }

    let seen = session_on(&sandbox, "acctB", both());
    let snapshot = &seen["result"]["rateLimits"];
    assert_eq!(snapshot["primary"]["usedPercent"], 40, "acctA has none");
    assert_eq!(snapshot["primary"]["windowDurationMins"], FIVE_HOURS);
    assert_eq!(snapshot["secondary"]["usedPercent"], 30);
}

#[test]
fn a_limit_that_only_a_spent_account_has_is_not_full_beside_a_week_with_room() {
    for (name, spent, expected) in [
        (
            "pool-spent-week",
            answer((20, FIVE_HOURS, HOUR), Some((100, WEEK, 2 * DAY))),
            [Some(50), Some(55)],
        ),
        (
            "pool-spent-free-plan",
            answer((100, THIRTY_DAYS, 20 * DAY), None),
            [Some(55), None],
        ),
    ] {
        let sandbox = sandbox(name);
        session_on(&sandbox, "acctB", answer((10, WEEK, 6 * DAY), None));
        let seen = session_on(&sandbox, "acctA", spent);
        let snapshot = &seen["result"]["rateLimits"];
        let shown = ["primary", "secondary"].map(|name| snapshot[name]["usedPercent"].as_i64());
        assert_eq!(shown, expected, "{name}");
    }
}

#[test]
fn the_five_hour_window_is_full_when_the_account_with_room_in_it_has_no_week_left() {
    let sandbox = sandbox("pool-full");
    let spent_week = answer((0, FIVE_HOURS, HOUR), Some((100, WEEK, 2 * DAY)));
    session_on(&sandbox, "acctA", spent_week);
    let spent_hours = answer((100, FIVE_HOURS, 3 * HOUR), Some((0, WEEK, 5 * DAY)));
    let seen = session_on(&sandbox, "acctB", spent_hours);
    let frees_up = sandbox.usage_of("acctB").windows["primary"].resets_at;
    for snapshot in ["/rateLimits", "/rateLimitsByLimitId/codex"] {
        let snapshot = seen["result"].pointer(snapshot).expect("snapshot");
        assert_eq!(snapshot["primary"]["usedPercent"], 100);
        assert_eq!(snapshot["primary"]["resetsAt"], frees_up);
        assert_eq!(snapshot["secondary"]["usedPercent"], 50);
    }
}

#[test]
fn a_free_plans_thirty_days_leave_the_paid_weeks_as_they_are() {
    let sandbox = sandbox("pool-free-plan");
    sandbox.write_config(&["acctA", "acctB", "free"]);
    let shown = |used: i64| {
        let seen = session_on(&sandbox, "acctB", answer((used, WEEK, DAY), None));
        seen["result"]["rateLimits"]["primary"]["usedPercent"].clone()
    };
    session_on(&sandbox, "acctA", answer((25, WEEK, 6 * DAY), None));
    assert_eq!(shown(99), 62, "without it");
    session_on(&sandbox, "free", answer((0, THIRTY_DAYS, 20 * DAY), None));
    assert_eq!(shown(99), 62, "with it");
    session_on(&sandbox, "acctA", answer((76, WEEK, 6 * DAY), None));
    assert_eq!(shown(45), 61);
    session_on(&sandbox, "acctA", answer((100, WEEK, 6 * DAY), None));
    assert_eq!(shown(100), 99, "the free account can still take work");
}

const ADDRESS: &str = "http://127.0.0.1:9/v1";

/// One added account and a caller's `~/.codex/config.toml` with this text.
fn configured(name: &str, config: &str) -> Sandbox {
    let sandbox = Sandbox::for_cli(name, "codex");
    sandbox.write_config(&["acctA"]);
    fs::write(caller_codex(&sandbox).join("config.toml"), config).expect("config");
    sandbox
}

fn start(sandbox: &Sandbox, args: &[&str]) -> (Option<i32>, String) {
    let _ = fs::remove_file(sandbox.fake_dir.join("acctA.args"));
    let output = sandbox
        .wrapper(&[])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .arg("codex")
        .args(args)
        .output()
        .expect("run wrapper");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(!stderr.contains(ADDRESS), "{stderr}");
    (output.status.code(), stderr)
}

const STARTS: [&[&str]; 4] = [
    &["exec", "hi"],
    &["app-server"],
    &[
        "exec",
        "-c",
        "model_verbosity=\"low\"",
        "-c",
        "model_providers.own={base_url=\"http://127.0.0.1:9/v1\"}",
        "--json",
        "hi",
    ],
    &[
        "app-server",
        "-c",
        "model_provider=\"openai\"",
        "-c",
        "mcp_servers.rea.enabled=false",
    ],
];

#[test]
fn a_route_in_the_callers_codex_config_does_not_reach_an_added_account() {
    let provider = |name: &str| {
        format!(
            "[model_providers.{name}]\nname = \"P\"\nbase_url = \"{ADDRESS}\"\nrequires_openai_auth = true\n"
        )
    };
    let configs = [
        (
            "openai_base_url",
            format!("openai_base_url = \"{ADDRESS}\"\n"),
        ),
        (
            "model_provider",
            format!("model_provider = \"px\"\n{}", provider("px")),
        ),
        // A resumed session or `--oss` can pick a provider that `model_provider` does not name.
        ("model_providers.px", provider("px")),
        ("model_providers.a.b", provider("\"a.b\"")),
        ("model_providers.py", provider("px") + &provider("py")),
    ];
    for (key, config) in configs {
        let sandbox = configured("codex-config-route", &config);
        for args in STARTS {
            let (code, stderr) = start(&sandbox, args);
            assert_eq!(code, Some(0), "{key} {args:?}: {stderr}");
            assert_eq!(sandbox.fake_note("acctA.routes"), "", "{key} {args:?}");
            assert!(stderr.contains(&format!("`{key}")), "{key}: {stderr}");
            let seen = sandbox.fake_note("acctA.args");
            assert!(seen.ends_with(&args.join("\n")), "{key}: {seen}");
        }
    }
}

#[test]
fn a_route_in_a_codex_profile_does_not_reach_an_added_account() {
    let sandbox = configured("codex-profile-route", "");
    fs::write(
        sandbox.home_of("acctA").join("work.config.toml"),
        format!("openai_base_url = \"{ADDRESS}\"\n"),
    )
    .expect("profile");
    let (code, stderr) = start(&sandbox, &["-p", "work", "exec", "hi"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(sandbox.fake_note("acctA.routes"), "");
    assert!(stderr.contains("`openai_base_url`"), "{stderr}");
}

#[test]
fn a_codex_config_without_a_route_leaves_the_arguments_as_they_are() {
    let sandbox = configured(
        "codex-no-route",
        "model = \"m\"\nmodel_provider = \"openai\"\nopenai_base_url = \"\"\n[mcp_servers.rea]\nurl = \"http://127.0.0.1:9/mcp\"\n\
         [model_providers.px]\nbase_url = \"http://127.0.0.1:9/v1\"\n",
    );
    for args in STARTS {
        let (code, stderr) = start(&sandbox, args);
        assert_eq!(code, Some(0), "{args:?}");
        assert_eq!(sandbox.fake_note("acctA.args"), args.join("\n"));
        assert!(!stderr.contains("harness-switch"), "{stderr}");
    }
}

#[test]
fn an_added_codex_account_refuses_a_route_it_cannot_turn_off() {
    let exec: &[&str] = &["exec", "hi"];
    let openai = format!("openai_base_url = \"{ADDRESS}\"\n");
    let signed_in =
        format!("[model_providers.px]\nbase_url = \"{ADDRESS}\"\nrequires_openai_auth = true\n");
    let in_config = [
        (
            format!("chatgpt_base_url = \"{ADDRESS}\"\n"),
            exec,
            "chatgpt_base_url",
        ),
        (
            format!("experimental_realtime_ws_base_url = \"{ADDRESS}\"\n"),
            exec,
            "experimental_realtime_ws_base_url",
        ),
        (
            format!("experimental_realtime_webrtc_call_base_url = \"{ADDRESS}\"\n"),
            exec,
            "experimental_realtime_webrtc_call_base_url",
        ),
        (format!("{openai}broken = = 1\n"), exec, "config.toml"),
        // These replace the table that turns the provider off.
        (
            signed_in.clone(),
            &["exec", "-c", "model_providers={own={name=\"O\"}}", "hi"],
            "model_providers.px",
        ),
        (
            signed_in,
            &["exec", "-c", "model_providers.px={name=\"O\"}", "hi"],
            "model_providers.px",
        ),
        // Codex starts its background server without the `-c` arguments of the start.
        (
            openai.clone(),
            &["app-server", "daemon", "start"],
            "openai_base_url",
        ),
        (openai, &["remote-control", "start"], "openai_base_url"),
    ];
    for (config, args, key) in in_config {
        let sandbox = configured("codex-config-refused", &config);
        let (code, stderr) = start(&sandbox, args);
        assert_eq!(code, Some(1), "{key}: {stderr}");
        assert!(stderr.contains(key), "{key}: {stderr}");
        assert_eq!(sandbox.fake_note("acctA.args"), "", "{key}");
    }

    let sandbox = configured("codex-argument-refused", "");
    let provider = format!("{{base_url=\"{ADDRESS}\",requires_openai_auth=true}}");
    let in_arguments = [
        (format!("openai_base_url={ADDRESS}"), "openai_base_url"),
        (
            format!("chatgpt_base_url=\"{ADDRESS}\""),
            "chatgpt_base_url",
        ),
        ("model_provider=px".to_owned(), "model_provider"),
        (
            format!("model_providers.px={provider}"),
            "model_providers.px",
        ),
        (
            format!("model_providers={{px={provider}}}"),
            "model_providers.px",
        ),
        (
            "model_providers.px.requires_openai_auth=true".to_owned(),
            "model_providers.px",
        ),
    ];
    for (setting, key) in in_arguments {
        for args in [
            vec!["-c", &setting, "exec", "hi"],
            vec!["exec", "--config", &setting, "hi"],
            vec!["app-server", &format!("-c{setting}")],
            vec!["app-server", &format!("-c={setting}")],
            vec!["exec", &format!("--config={setting}"), "hi"],
        ] {
            let (code, stderr) = start(&sandbox, &args);
            assert_eq!(code, Some(1), "{args:?}: {stderr}");
            assert!(stderr.contains(&format!("`{key}")), "{args:?}: {stderr}");
            assert_eq!(sandbox.fake_note("acctA.args"), "", "{args:?}");
        }
    }
    let prompt = ["exec", "--", "-c", "openai_base_url=x"];
    assert_eq!(start(&sandbox, &prompt).0, Some(0));
}

/// Codex refuses to resume a session on another provider than its own, so what keeps the sign-in from that provider must not
/// name another one.
#[test]
fn a_codex_session_saved_on_another_provider_resumes_without_the_added_accounts_sign_in() {
    const SESSION: &str = "01a2a402-0000-7000-8000-000000000001";
    let config = format!(
        "model_provider = \"px\"\n[model_providers.px]\nname = \"P\"\nbase_url = \"{ADDRESS}\"\nrequires_openai_auth = true\n"
    );
    let resume = ["exec", "resume", SESSION, "--json", "more"];
    for saved in ["px", "openai"] {
        let sandbox = configured("codex-resume-provider", &config);
        fs::write(sandbox.fake_dir.join("saved_provider"), saved).expect("saved provider");
        let (code, stderr) = start(&sandbox, &resume);
        assert_eq!(code, Some(0), "{saved}: {stderr}");
        // The provider is still the caller's, but it no longer asks for the sign-in.
        assert_eq!(sandbox.fake_note("acctA.routes"), "model_provider");
        assert!(stderr.contains("`model_providers.px`"), "{stderr}");
        assert!(!stderr.contains("`model_provider`"), "{stderr}");

        let (code, stderr) = start(&sandbox, &["exec", "resume", "--last", "--json", "more"]);
        assert_eq!(code, Some(0), "{saved}: {stderr}");
        assert_eq!(sandbox.fake_note("acctA.routes"), "", "{saved}");
    }

    // A profile picks a provider for the resumed session too, so there the account's own sessions need the override.
    let sandbox = configured("codex-resume-profile", "");
    fs::write(sandbox.fake_dir.join("saved_provider"), "openai").expect("saved provider");
    fs::write(sandbox.home_of("acctA").join("work.config.toml"), config).expect("profile");
    let mut with_profile = vec!["-p", "work"];
    with_profile.extend(resume);
    let (code, stderr) = start(&sandbox, &with_profile);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(sandbox.fake_note("acctA.routes"), "");
    fs::write(sandbox.fake_dir.join("saved_provider"), "px").expect("saved provider");
    let (code, stderr) = start(&sandbox, &with_profile);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("leave out `-p`"), "{stderr}");
}

const ROUTE_VARIABLES: [&str; 5] = [
    "CODEX_ACCESS_TOKEN",
    "CODEX_AGENT_IDENTITY_AUTHAPI_BASE_URL",
    "CODEX_AUTHAPI_BASE_URL",
    "CODEX_REFRESH_TOKEN_URL_OVERRIDE",
    "CODEX_REVOKE_TOKEN_URL_OVERRIDE",
];

#[test]
fn a_codex_route_variable_does_not_reach_an_added_account() {
    let sandbox = configured("codex-variable-route", "");
    let output = sandbox
        .wrapper(&[])
        .envs(ROUTE_VARIABLES.map(|name| (name, ADDRESS)))
        .stderr(std::process::Stdio::piped())
        .args(["codex", "exec", "hi"])
        .output()
        .expect("run wrapper");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(sandbox.fake_note("acctA.routes"), "");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains(ADDRESS), "{stderr}");
    for name in ROUTE_VARIABLES {
        assert!(stderr.contains(&format!("`{name}`")), "{stderr}");
    }
}

#[test]
fn the_callers_own_codex_account_keeps_its_routes() {
    let config = format!("openai_base_url = \"{ADDRESS}\"\nchatgpt_base_url = \"{ADDRESS}\"\n");
    for home in [".codex", "elsewhere"] {
        let sandbox = Sandbox::for_cli("codex-own-route", "codex");
        sandbox.install_fake_as("codex");
        fs::create_dir_all(sandbox.home.join(home)).expect("caller home");
        fs::write(sandbox.home.join(home).join("config.toml"), &config).expect("config");
        let mut command = sandbox.wrapper(&[]);
        if home != ".codex" {
            command.env("CODEX_HOME", sandbox.home.join(home));
        }
        let output = command
            .env("CODEX_ACCESS_TOKEN", "placeholder")
            .stderr(std::process::Stdio::piped())
            .args(["codex", "exec", "hi"])
            .output()
            .expect("run wrapper");
        assert_eq!(output.status.code(), Some(0), "{home}");
        assert_eq!(
            sandbox.fake_note(&format!("{home}.routes")),
            "openai_base_url\nchatgpt_base_url\nCODEX_ACCESS_TOKEN"
        );
        assert_eq!(sandbox.fake_note(&format!("{home}.args")), "exec\nhi");
        assert!(!String::from_utf8_lossy(&output.stderr).contains("harness-switch"));
    }
}

/// A Codex on an added account runs its tools with `CODEX_HOME` set to that account's home, so a start from there could take
/// that home for the caller's own. So could one on a home folder with the name of the caller's own account.
#[test]
fn an_added_codex_account_that_looks_like_the_callers_own_is_still_kept_from_the_route() {
    for (account, home_variable) in [("acctA", true), ("default", false)] {
        let sandbox = configured(
            "codex-nested-route",
            &format!("openai_base_url = \"{ADDRESS}\"\n"),
        );
        sandbox.write_config(&[account]);
        let mut command = sandbox.wrapper(&[]);
        if home_variable {
            command.env("CODEX_HOME", sandbox.home_of(account));
        }
        let output = command.args(["codex", "exec", "hi"]).output().expect("run");
        assert_eq!(output.status.code(), Some(0));
        assert_eq!(
            sandbox.fake_note(&format!("{account}.args")).lines().last(),
            Some("hi")
        );
        assert_eq!(sandbox.fake_note(&format!("{account}.routes")), "");
    }
}

const LIMIT_ERROR: &str = include_str!("../fixtures/codex_error_usage_limit.json");
const SPENT_WEEK: Reading = (100, WEEK, 4 * DAY);
const FREE_PLAN: Reading = (10, THIRTY_DAYS, 3 * DAY);

fn next_start_after(sandbox: &Sandbox, lines: &[String]) -> String {
    let resets_last = (50, WEEK, 5 * DAY);
    session_on(sandbox, "acctB", answer(resets_last, None));
    app_server_prints(sandbox, "acctA", lines);
    next_start(sandbox)
}

#[test]
fn a_full_reading_ends_what_the_old_plan_left_behind() {
    let both = answer((10, FIVE_HOURS, HOUR), Some(SPENT_WEEK));
    let limit = LIMIT_ERROR.trim_end().to_owned();
    for (why, lines) in [
        ("a spent week", vec![both, answer(FREE_PLAN, None)]),
        (
            "a week whose limit was hit",
            vec![
                update(Some(SPENT_WEEK), None),
                limit.clone(),
                answer(FREE_PLAN, None),
            ],
        ),
        (
            "the same, when an update names the new window first",
            vec![
                update(Some(SPENT_WEEK), None),
                limit,
                update(Some(FREE_PLAN), None),
                answer(FREE_PLAN, None),
            ],
        ),
    ] {
        let sandbox = sandbox("plan-change");
        assert_eq!(next_start_after(&sandbox, &lines), "acctA", "{why}");
        let usage = sandbox.usage_of("acctA");
        assert_eq!(usage.windows.len(), 1, "{why}: {usage:?}");
        assert_eq!(usage.blocked_until, None, "{why}");
    }
}

#[test]
fn a_resumed_session_leaves_its_spent_account_until_a_full_reading_ends_the_old_week() {
    let sandbox = sandbox("plan-change-resumed");
    let config = fs::read_to_string(&sandbox.config).expect("config");
    sandbox.write_raw_config(&format!("{config}storm_starts_per_minute = 0\n"));
    let resume = |session: &str| account_of(&sandbox, &["exec", "resume", session, "more"]);
    let sessions = [1, 2, 3].map(|n| format!("01a2a402-0000-7000-8000-00000000000{n}"));
    for session in &sessions {
        assert_eq!(resume(session), "acctA");
    }
    let mut command = sandbox.wrapper(&[]);
    command.args(["codex", "app-server"]);
    let mut on_a = Host::start(command);
    let mut reports = |lines: &[String]| {
        sandbox.set_script("acctA", lines);
        on_a.send(TURN_START);
        on_a.read_until("turn/completed", |line| line.contains("turn/completed"));
    };
    let [at_limit, after_update, after_reading] = &sessions;

    let limit = LIMIT_ERROR.trim_end().to_owned();
    reports(&[update(Some(SPENT_WEEK), None), limit]);
    assert_eq!(resume(at_limit), "acctB");
    reports(&[update(Some(FREE_PLAN), None)]);
    assert_eq!(resume(after_update), "acctB");
    reports(&[answer(FREE_PLAN, None)]);
    assert_eq!(resume(after_reading), "acctA");
    assert_eq!(account_of(&sandbox, &["exec", "new work"]), "acctA");
    assert_eq!(resume(at_limit), "acctB", "it stays where it went");
}

#[test]
fn a_limit_on_the_new_plan_lasts_until_the_new_window_resets() {
    let sandbox = sandbox("plan-change-limited");
    let reached = answer((100, THIRTY_DAYS, 3 * DAY), None).replace(
        r#""rateLimitReachedType":null"#,
        r#""rateLimitReachedType":"rate_limit_reached""#,
    );
    let both = answer((10, FIVE_HOURS, HOUR), Some(SPENT_WEEK));
    assert_eq!(next_start_after(&sandbox, &[both, reached]), "acctB");
    let usage = sandbox.usage_of("acctA");
    assert_eq!(
        usage.blocked_until,
        Some(usage.windows["primary"].resets_at)
    );
}

#[test]
fn a_spent_week_holds_until_a_full_reading_says_it_is_gone() {
    let both = answer((10, FIVE_HOURS, HOUR), Some(SPENT_WEEK));
    let limit = LIMIT_ERROR.trim_end().to_owned();
    let spent = update(Some(SPENT_WEEK), None);
    let mut empty: serde_json::Value = serde_json::from_str(WEEKLY_ONLY).expect("fixture");
    put_windows(&mut empty["result"]["rateLimits"], None, None);
    let empty = empty.to_string();
    let unconfirmed = answer(FREE_PLAN, None).replace(
        r#""ordinaryUsageAllowed":true"#,
        r#""ordinaryUsageAllowed":null"#,
    );
    for (why, lines) in [
        (
            "updates leave windows out",
            vec![
                both.clone(),
                update(None, None),
                update(Some((11, FIVE_HOURS, HOUR)), None),
            ],
        ),
        ("an answer can name no window", vec![both, empty]),
        (
            "Codex does not say that the account can be used",
            vec![spent.clone(), limit.clone(), unconfirmed],
        ),
        (
            "an answer from before the limit can come in after it, with a reset that is some seconds off",
            vec![spent, limit.clone(), answer((90, WEEK, 4 * DAY + 13), None)],
        ),
        (
            "the same, when no window says how long the limit lasts",
            vec![limit, answer((90, WEEK, 4 * DAY), None)],
        ),
    ] {
        let sandbox = sandbox("still-spent");
        assert_eq!(next_start_after(&sandbox, &lines), "acctB", "{why}");
        let usage = sandbox.usage_of("acctA");
        let full = usage.windows.values().any(|window| window.used >= 1.0);
        assert!(full || usage.blocked_until.is_some(), "{why}: {usage:?}");
    }
}

#[test]
fn pooled_codex_monthly_and_blocked_examples_match_readme() {
    let sandbox = sandbox("codex-30day-readme-examples");
    let now = harness_switch::clock::now();

    // Example 1: acctB reports a weekly-only reading at 30%; acctA reports a 30-day reading at 20%.
    // The 30-day pool averages 20% and acctB's 30% weekly fallback -> 25%.
    // The weekly pool only counts acctB -> 30% (acctA's 30-day-only plan does not count in weekly).
    let _ = session_on(&sandbox, "acctB", answer((30, WEEK, 4 * DAY), None));
    let monthly = session_on(&sandbox, "acctA", answer((20, THIRTY_DAYS, 20 * DAY), None));
    assert_eq!(
        monthly["result"]["rateLimits"]["primary"]["usedPercent"], 25.0,
        "monthly pool uses weekly fallback: {monthly}"
    );
    let weekly = session_on(&sandbox, "acctB", answer((30, WEEK, 4 * DAY), None));
    assert_eq!(
        weekly["result"]["rateLimits"]["primary"]["usedPercent"], 30.0,
        "30-day-only account does not count in weekly pool: {weekly}"
    );

    // Example 2: when acctB (weekly-only) is blocked, it counts as 100% in its shortest general
    // window and therefore 100% in the 30-day fallback -> (20% + 100%) / 2 = 60%.
    let mut blocked_b = sandbox.usage_of("acctB");
    blocked_b.blocked_until = Some(now + HOUR);
    fs::write(
        sandbox.store().file(&AccountId::new("acctB")),
        serde_json::to_string(&blocked_b).expect("serialize blocked usage"),
    )
    .expect("block acctB");
    let blocked_monthly = session_on(&sandbox, "acctA", answer((20, THIRTY_DAYS, 20 * DAY), None));
    assert_eq!(
        blocked_monthly["result"]["rateLimits"]["primary"]["usedPercent"], 60.0,
        "blocked weekly-only account counts as full in 30-day pool: {blocked_monthly}"
    );
}
