//! Which launches storm control and priming count: only one that sends a prompt, but every one of a burst before that.

use std::sync::Barrier;
use std::thread;

use harness_switch::clock;
use harness_switch::sessions::Sessions;

use crate::sandbox::{Host, INITIALIZE, Sandbox, line_of, user_message};

/// A CLI that gets its prompts on stdin.
struct Driven {
    cli: &'static str,
    args: &'static [&'static str],
    /// What an app asks to read usage, models or commands, and what the last answer has.
    check: Vec<String>,
    checked: &'static str,
    prompt: String,
    done: &'static str,
}

fn claude() -> Driven {
    Driven {
        cli: "claude",
        args: &[
            "claude",
            "--output-format",
            "stream-json",
            "--verbose",
            "--input-format",
            "stream-json",
        ],
        check: vec![
            line_of(INITIALIZE),
            r#"{"type":"control_request","request_id":"usage","request":{"subtype":"get_usage"}}"#
                .to_owned(),
        ],
        checked: r#""request_id":"usage""#,
        prompt: user_message("hi"),
        done: r#""type":"result""#,
    }
}

fn codex() -> Driven {
    Driven {
        cli: "codex",
        args: &["codex", "app-server"],
        check: vec![
            r#"{"id":1,"method":"initialize","params":{"clientInfo":{"name":"t","version":"0"}}}"#
                .to_owned(),
            r#"{"id":"turn/start","method":"account/rateLimits/read"}"#.to_owned(),
        ],
        checked: r#""rateLimits""#,
        prompt: r#"{"id":3,"method":"turn/start","params":{"threadId":"t","input":[]}}"#.to_owned(),
        done: "turn/completed",
    }
}

#[cfg(target_os = "linux")]
fn antigravity() -> Driven {
    let session = "5f4f5ae2-9519-40ca-add4-f76886ed463d";
    Driven {
        cli: "antigravity",
        args: &["agy", "acp"],
        check: vec![
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#.to_owned(),
            r#"{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/"}}"#.to_owned(),
        ],
        checked: r#""sessionId""#,
        prompt: format!(
            r#"{{"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{{"sessionId":"{session}","prompt":[]}}}}"#
        ),
        done: "stopReason",
    }
}

fn driven() -> Vec<Driven> {
    vec![
        claude(),
        codex(),
        #[cfg(target_os = "linux")]
        antigravity(),
    ]
}

impl Driven {
    /// Two accounts, of which every launch takes the first until that has `storm` starts.
    fn sandbox(&self, name: &str, storm: usize) -> Sandbox {
        let sandbox = Sandbox::for_cli(&format!("{name}-{}", self.cli), self.cli);
        sandbox.write_config(&["acctA", "acctB"]);
        configure(
            &sandbox,
            &format!(
                "strategy = 'fill-first'\nprime_idle_windows = false\nstorm_starts_per_minute = {storm}\n"
            ),
        );
        sandbox
    }

    /// Starts the CLI and asks what a status check asks.
    fn open(&self, sandbox: &Sandbox) -> Host {
        let mut command = sandbox.wrapper(&[]);
        command.args(self.args);
        let mut host = Host::start(command);
        for line in &self.check {
            host.send(line);
        }
        host.read_until("the status", |line| line.contains(self.checked));
        host
    }

    fn check_status(&self, sandbox: &Sandbox) {
        let (_, status) = self.open(sandbox).finish();
        assert_eq!(status.code(), Some(0), "{}", self.cli);
    }

    fn prompt(&self, host: &mut Host) {
        host.send(&self.prompt);
        host.read_until("the end of the turn", |line| line.contains(self.done));
    }
}

fn configure(sandbox: &Sandbox, options: &str) {
    let config = std::fs::read_to_string(&sandbox.config).expect("config");
    sandbox.write_raw_config(&format!("{config}{options}"));
}

/// The recent starts on acctA and acctB.
fn starts(sandbox: &Sandbox) -> [u32; 2] {
    let census = Sessions::new(&sandbox.state, sandbox.cli).census(clock::now(), 3_600);
    ["acctA", "acctB"].map(|name| {
        let id = harness_switch::usage::AccountId::new(name);
        census.get(&id).map_or(0, |count| count.recent_starts)
    })
}

fn primed(sandbox: &Sandbox) -> Vec<String> {
    let primes = Sessions::new(&sandbox.state, sandbox.cli).primes(clock::now());
    primes.accounts.keys().map(ToString::to_string).collect()
}

fn logged(sandbox: &Sandbox, entry: &str) -> usize {
    sandbox.decision_log().matches(entry).count()
}

#[test]
fn a_status_check_counts_no_start_and_leaves_the_best_account_to_the_next_chat() {
    for cli in driven() {
        let sandbox = cli.sandbox("status-check", 1);
        for _ in 0..3 {
            cli.check_status(&sandbox);
            assert_eq!(starts(&sandbox), [0, 0], "{}", cli.cli);
        }
        let mut chat = cli.open(&sandbox);
        cli.prompt(&mut chat);
        assert_eq!(starts(&sandbox), [1, 0], "{}", cli.cli);
        cli.prompt(&mut chat);
        chat.finish();
        assert_eq!(starts(&sandbox), [1, 0], "{}: once, for good", cli.cli);
        assert_eq!(logged(&sandbox, " pick account=acctA "), 4, "{}", cli.cli);
        cli.check_status(&sandbox);
        assert_eq!(logged(&sandbox, " pick account=acctB "), 1, "{}", cli.cli);
    }
}

#[test]
fn launches_at_the_same_moment_spread_before_any_of_them_has_a_prompt() {
    for cli in driven() {
        for (storm, launches, expected) in [(1, 2, [1, 1]), (4, 5, [4, 1])] {
            let sandbox = cli.sandbox("burst", storm);
            let gate = Barrier::new(launches);
            let open: Vec<Host> = thread::scope(|scope| {
                let launches: Vec<_> = (0..launches)
                    .map(|_| {
                        scope.spawn(|| {
                            gate.wait();
                            cli.open(&sandbox)
                        })
                    })
                    .collect();
                let opened = launches.into_iter();
                opened
                    .map(|launch| launch.join().expect("a launch"))
                    .collect()
            });
            assert_eq!(starts(&sandbox), expected, "{}", cli.cli);
            for host in open {
                host.finish();
            }
            assert_eq!(starts(&sandbox), [0, 0], "{}: none had a prompt", cli.cli);
        }
    }
}

/// An app can stop its status check with a signal the wrapper never sees.
#[test]
fn a_killed_status_check_counts_no_start() {
    for cli in driven() {
        let sandbox = cli.sandbox("killed", 1);
        let host = cli.open(&sandbox);
        assert_eq!(starts(&sandbox), [1, 0], "{}: while it runs", cli.cli);
        drop(host);
        assert_eq!(starts(&sandbox), [0, 0], "{}", cli.cli);
    }
}

#[test]
fn a_start_whose_prompt_is_in_its_arguments_counts_at_once() {
    let mut launches: Vec<(&'static str, &[&str])> = vec![
        ("claude", &["claude", "-p", "hi"]),
        (
            "claude",
            &["claude", "-p", "hi", "--output-format=stream-json"],
        ),
        ("codex", &["codex", "exec", "hi"]),
        ("codex", &["codex", "exec", "--json", "hi"]),
    ];
    if cfg!(target_os = "linux") {
        launches.push(("antigravity", &["agy", "-p", "hi"]));
        launches.push(("antigravity", &["agy", "-p", "hi", "--output-format=json"]));
    }
    for (cli, args) in launches {
        let sandbox = Sandbox::for_cli("one-shot", cli);
        sandbox.write_config(&["acctA", "acctB"]);
        let output = sandbox.wrapper(&[]).args(args).output().expect("run");
        assert!(output.status.success(), "{args:?}");
        assert_eq!(starts(&sandbox), [1, 0], "{args:?}");
    }
}

/// A review is a turn of its own.
#[test]
fn a_codex_review_counts_as_a_prompt() {
    let cli = codex();
    let sandbox = cli.sandbox("review", 1);
    let mut host = cli.open(&sandbox);
    host.send(r#"{"id":3,"method":"review/start","params":{"threadId":"t"}}"#);
    host.send(&cli.check[1]);
    host.read_until("the answer after the review", |line| {
        line.contains(cli.checked)
    });
    host.finish();
    assert_eq!(starts(&sandbox), [1, 0]);
}

#[test]
fn a_codex_goal_that_starts_no_turn_counts_no_start() {
    let cli = codex();
    let sandbox = cli.sandbox("goal-paused", 1);
    let mut host = cli.open(&sandbox);
    host.send(r#"{"id":3,"method":"thread/goal/get","params":{"threadId":"t"}}"#);
    host.send(
        r#"{"id":4,"method":"thread/goal/set","params":{"threadId":"t","objective":"o","status":"paused"}}"#,
    );
    host.read_until("the paused goal", |line| line.contains(r#""id":4"#));
    host.finish();
    assert_eq!(starts(&sandbox), [0, 0]);
}

/// Codex starts the turns of an active goal by itself, without a `turn/start` from the app.
#[test]
fn a_codex_goal_that_starts_turns_counts_once() {
    for prompts_too in [false, true] {
        let cli = codex();
        let sandbox = cli.sandbox("goal", 1);
        let mut chat = cli.open(&sandbox);
        chat.send(
            r#"{"id":3,"method":"thread/goal/set","params":{"threadId":"t","objective":"o"}}"#,
        );
        for _ in 0..2 {
            chat.read_until("the end of the goal's turn", |line| line.contains(cli.done));
        }
        if prompts_too {
            cli.prompt(&mut chat);
        }
        chat.finish();
        assert_eq!(starts(&sandbox), [1, 0], "prompts too: {prompts_too}");
        cli.check_status(&sandbox);
        assert_eq!(logged(&sandbox, " pick account=acctB "), 1);
    }
}

/// Then the host's requests come over the socket or go through another program, so nobody sees a prompt.
#[test]
fn a_codex_app_server_that_reads_no_requests_from_stdin_counts_at_once() {
    for args in [
        &["codex", "app-server", "--listen", "ws://127.0.0.1:0"][..],
        &["codex", "app-server", "--listen=unix://"],
        &["codex", "app-server", "proxy"],
    ] {
        let sandbox = codex().sandbox("no-stdin", 1);
        let mut command = sandbox.wrapper(&[]);
        let (_, status) = {
            command.args(args);
            Host::start(command).finish()
        };
        assert!(status.success(), "{args:?}");
        assert_eq!(starts(&sandbox), [1, 0], "{args:?}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn agys_own_usage_command_counts_no_start() {
    let sandbox = antigravity().sandbox("usage-command", 1);
    let mut command = sandbox.wrapper(&[]);
    let output = command.args(["agy", "usage", "--json"]).output();
    assert!(output.expect("run").status.success());
    assert_eq!(starts(&sandbox), [0, 0]);
}

/// acctA is the strategy's pick, and nothing has run on acctB, so its short window is idle.
fn priming(name: &str) -> Sandbox {
    let sandbox = Sandbox::new(name);
    sandbox.write_config(&["acctA", "acctB"]);
    let far = clock::now() + 86_400;
    sandbox.seed(
        "acctA",
        &[("five_hour", 0.1, far), ("seven_day", 0.1, far)],
        None,
    );
    sandbox
}

#[test]
fn a_status_check_leaves_the_prime_to_the_next_chat_which_keeps_it() {
    let sandbox = priming("prime-status-check");
    let cli = claude();
    for checks in 1..=2 {
        cli.check_status(&sandbox);
        assert_eq!(primed(&sandbox), [""; 0]);
        assert_eq!(logged(&sandbox, " prime account=acctB "), checks);
        assert_eq!(
            logged(&sandbox, " prime-released account=acctB "),
            checks,
            "{}",
            sandbox.decision_log()
        );
    }
    let mut chat = cli.open(&sandbox);
    cli.prompt(&mut chat);
    chat.finish();
    assert_eq!(logged(&sandbox, " prime account=acctB "), 3);
    assert_eq!(primed(&sandbox), ["acctB"]);
    assert_eq!(logged(&sandbox, " prime-released "), 2);
    cli.check_status(&sandbox);
    assert_eq!(logged(&sandbox, " pick account=acctA "), 1);
}

#[test]
fn of_launches_at_the_same_moment_only_one_primes() {
    let sandbox = priming("prime-burst");
    let cli = claude();
    let open = [cli.open(&sandbox), cli.open(&sandbox)];
    assert_eq!(primed(&sandbox), ["acctB"]);
    assert_eq!(logged(&sandbox, " prime account=acctB "), 1);
    assert_eq!(logged(&sandbox, " pick account=acctA "), 1);
    drop(open);
}

#[test]
fn a_resume_primes_only_when_its_known_session_has_been_idle_long_enough() {
    let claude = claude();
    let resumed = "0b8f6a52-3d7e-4a19-8c24-6f1e9d7b5a30";
    let forgotten = "1c9f7b63-4e8f-4b2a-9d35-7a2f0e8c6b41";
    for (name, idle, logged_as) in [
        ("warm", Some(3_000), " stay account=acctA "),
        (
            "boundary",
            Some(3_600),
            " prime account=acctB reason=cache-cold ",
        ),
        (
            "expired",
            Some(7_200),
            " prime account=acctB reason=cache-cold ",
        ),
        ("unknown", None, " pick account=acctA reason=new "),
    ] {
        let sandbox = priming(&format!("resume-{name}"));
        let sessions = Sessions::new(&sandbox.state, "claude");
        let bind = |session, idle| {
            let account = harness_switch::usage::AccountId::new("acctA");
            sessions
                .bind(session, &account, clock::now() - idle)
                .expect("bind");
        };
        bind(forgotten, 7_200);
        if let Some(idle) = idle {
            bind(resumed, idle);
        }
        let mut command = sandbox.wrapper(&[]);
        command.args(claude.args).args(["--resume", resumed]);
        let mut chat = Host::start(command);
        claude.prompt(&mut chat);
        chat.finish();
        assert_eq!(
            logged(&sandbox, logged_as),
            1,
            "{name}: {}",
            sandbox.decision_log()
        );
        let expected = if logged_as.contains("acctB") {
            [0, 1]
        } else {
            [1, 0]
        };
        assert_eq!(starts(&sandbox), expected, "{name}");
        assert_eq!(sessions.get(forgotten), None, "{name}: cleaned up");
    }
}

/// The session moves with its setup alone, and the host's next prompt may never come.
#[cfg(target_os = "linux")]
#[test]
fn an_acp_session_that_moved_counts_on_its_new_account_with_its_next_prompt() {
    for prompts_again in [false, true] {
        let cli = antigravity();
        let sandbox = cli.sandbox("moved", 1);
        sandbox.set_behavior("acctA", "limited");
        let mut host = cli.open(&sandbox);
        host.send(&cli.prompt);
        host.read_until("the limit", |line| line.contains(r#""id":3"#));
        if prompts_again {
            cli.prompt(&mut host);
        }
        host.finish();
        assert_eq!(starts(&sandbox), [1, u32::from(prompts_again)]);
        assert_eq!(logged(&sandbox, " switch from=acctA to=acctB "), 1);
    }
}

#[test]
fn preference_spreads_pending_chats_across_priorities_for_every_cli() {
    for cli in driven() {
        let sandbox = cli.sandbox("prefer-storm", 1);
        sandbox.prefer("acctB");
        let first = cli.open(&sandbox);
        assert_eq!(starts(&sandbox), [0, 1], "{}", cli.cli);
        configure(
            &sandbox,
            &format!("[{}.accounts.acctB]\npriority = -1\n", cli.cli),
        );
        let second = cli.open(&sandbox);
        assert_eq!(starts(&sandbox), [1, 1], "{}", cli.cli);
        first.finish();
        second.finish();
        let third = cli.open(&sandbox);
        assert_eq!(starts(&sandbox), [0, 1], "{}", cli.cli);
        third.finish();
    }
}

#[test]
fn preference_beats_idle_priming_without_taking_its_slot() {
    let sandbox = priming("prefer-prime");
    sandbox.prefer("acctA");
    let cli = claude();
    let mut chat = cli.open(&sandbox);
    cli.prompt(&mut chat);
    chat.finish();
    assert_eq!(starts(&sandbox), [1, 0]);
    assert!(primed(&sandbox).is_empty());
    assert!(
        sandbox
            .wrapper(&[])
            .args(["account", "unprefer", "claude"])
            .status()
            .expect("clear")
            .success()
    );
    let mut chat = cli.open(&sandbox);
    cli.prompt(&mut chat);
    chat.finish();
    assert_eq!(primed(&sandbox), ["acctB"]);
}
