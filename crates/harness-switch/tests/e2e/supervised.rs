use serde_json::Value;

use crate::sandbox::{
    ASSISTANT_LIMIT, Host, INITIALIZE, REJECTED, RESULT_LIMIT, SESSION, Sandbox, line_of, type_of,
    user_message,
};

fn start(sandbox: &Sandbox) -> Host {
    let mut command = sandbox.wrapper(&[]);
    command.args(sandbox.stream_args());
    let mut host = Host::start(command);
    host.send(&line_of(INITIALIZE));
    host.send(&user_message("Reply with just: ok"));
    host
}

fn parsed(line: &str) -> Value {
    serde_json::from_str(line).expect("host output is json")
}

fn count_type(lines: &[String], kind: &str) -> usize {
    lines.iter().filter(|line| type_of(line) == kind).count()
}

fn result_text(lines: &[String]) -> String {
    let result = lines
        .iter()
        .rev()
        .find(|line| type_of(line) == "result")
        .expect("a result line");
    parsed(result)["result"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

#[test]
fn limit_on_the_first_account_moves_the_session_to_the_second() {
    let sandbox = Sandbox::new("switch");
    sandbox.write_config(&["acctA", "acctB"]);
    sandbox.set_behavior("acctA", "limited");
    let mut host = start(&sandbox);
    host.read_until_type("result");
    let (lines, status) = host.finish();

    assert_eq!(status.code(), Some(0));
    assert_eq!(count_type(&lines, "control_response"), 1, "{lines:#?}");
    for line in &lines {
        assert!(
            !line.contains("rate_limit") && !line.contains("usage_limit_reached"),
            "{line}"
        );
    }
    assert_eq!(result_text(&lines), "ok from acctB");

    let b_args: Vec<_> = sandbox
        .fake_note("acctB.args")
        .lines()
        .map(str::to_owned)
        .collect();
    let resume_at = b_args
        .iter()
        .position(|a| a == "--resume")
        .expect("--resume");
    assert_eq!(b_args[resume_at + 1], SESSION);
    assert!(
        !b_args.iter().any(|a| a.starts_with("--session-id")),
        "{b_args:?}"
    );
    assert!(b_args.windows(2).any(|pair| pair == ["--model", "opus"]));

    let b_stdin = sandbox.fake_note("acctB.stdin");
    let b_lines: Vec<_> = b_stdin.lines().collect();
    assert_eq!(b_lines.len(), 2, "{b_lines:#?}");
    assert_eq!(b_lines[0], line_of(INITIALIZE));
    let continued = parsed(b_lines[1]);
    assert_eq!(continued["type"], "user");
    assert_eq!(continued["message"]["content"], "continue");
    assert_eq!(continued["session_id"], SESSION);

    let blocked = sandbox.usage_of("acctA");
    assert_eq!(blocked.blocked_until, Some(1_796_968_800));
    assert_eq!(sandbox.usage_of("acctB").blocked_until, None);
    let log = sandbox.decision_log();
    assert!(log.contains("pick account=acctA"), "{log}");
    assert!(
        log.contains(&format!("switch from=acctA to=acctB session={SESSION}")),
        "{log}"
    );
    // The next launch of this session comes back to the account it moved to.
    let binding = harness_switch::sessions::Sessions::new(&sandbox.state, "claude")
        .get(SESSION)
        .expect("session bound");
    assert_eq!(binding.account.as_str(), "acctB");
}

#[test]
fn when_every_account_is_limited_the_limit_lines_reach_the_host_unchanged() {
    let sandbox = Sandbox::new("all-limited-one");
    sandbox.write_config(&["acctA"]);
    sandbox.set_behavior("acctA", "limited");
    let mut host = start(&sandbox);
    host.read_until_type("result");
    let (lines, status) = host.finish();

    assert_eq!(status.code(), Some(0));
    let expected = [
        line_of(REJECTED),
        line_of(ASSISTANT_LIMIT),
        line_of(RESULT_LIMIT),
    ];
    let start_at = lines
        .iter()
        .position(|l| *l == expected[0])
        .expect("rejected line");
    assert_eq!(lines[start_at..start_at + 3], expected, "{lines:#?}");
    assert!(sandbox.decision_log().contains("no-account-left"));
}

#[test]
fn after_switching_through_every_account_the_last_limit_is_shown_to_the_host() {
    let sandbox = Sandbox::new("all-limited-two");
    sandbox.write_config(&["acctA", "acctB"]);
    sandbox.set_behavior("acctA", "limited");
    sandbox.set_behavior("acctB", "limited");
    let mut host = start(&sandbox);
    host.read_until_type("result");
    let (lines, _) = host.finish();

    assert_eq!(count_type(&lines, "control_response"), 1, "{lines:#?}");
    for expected in [REJECTED, ASSISTANT_LIMIT, RESULT_LIMIT] {
        assert_eq!(
            lines.iter().filter(|l| **l == line_of(expected)).count(),
            1,
            "{lines:#?}"
        );
    }
    let log = sandbox.decision_log();
    assert!(log.contains("switch from=acctA to=acctB"), "{log}");
    assert!(log.contains("no-account-left"), "{log}");
    assert!(sandbox.usage_of("acctB").blocked_until.is_some());
}

#[test]
fn a_session_that_never_hits_a_limit_is_forwarded_untouched() {
    let sandbox = Sandbox::new("no-limit");
    sandbox.write_config(&["acctA", "acctB"]);
    let mut host = start(&sandbox);
    host.read_until_type("result");
    let (lines, status) = host.finish();
    assert_eq!(status.code(), Some(0));
    assert_eq!(count_type(&lines, "control_response"), 1);
    assert_eq!(result_text(&lines), "ok from acctA");
    assert!(sandbox.fake_note("acctB.args").is_empty());
}

#[test]
fn supervised_exit_code_is_the_childs() {
    let sandbox = Sandbox::new("exit-code");
    sandbox.write_config(&["acctA"]);
    sandbox.set_behavior("acctA", "exit3");
    let mut host = start(&sandbox);
    host.read_until_type("result");
    let (_, status) = host.finish();
    assert_eq!(status.code(), Some(3));
}

#[cfg(unix)]
#[test]
fn a_child_killed_by_a_signal_exits_128_plus_the_signal() {
    let sandbox = Sandbox::new("signal-exit");
    sandbox.write_config(&["acctA"]);
    sandbox.set_behavior("acctA", "die");
    let mut host = start(&sandbox);
    host.read_until_type("result");
    let (_, status) = host.finish();
    assert_eq!(status.code(), Some(128 + 15));
}

#[cfg(unix)]
#[test]
fn a_termination_signal_sent_to_the_wrapper_reaches_the_cli() {
    let sandbox = Sandbox::new("signal-forward");
    sandbox.write_config(&["acctA"]);
    let mut command = sandbox.wrapper(&[]);
    command.args(sandbox.stream_args());
    let mut host = Host::start(command);
    host.send(&line_of(INITIALIZE));
    host.read_until_type("control_response");
    host.terminate_wrapper();
    let (_, status) = host.wait();
    assert_eq!(status.code(), Some(128 + 15));
}
