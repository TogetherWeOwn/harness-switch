use std::path::PathBuf;

use harness_switch::sessions::Sessions;
use harness_switch::usage::{AccountId, Window};
use serde_json::Value;

use crate::sandbox::{
    ASSISTANT_LIMIT, Host, INITIALIZE, REJECTED, RESULT_LIMIT, Running, SESSION, Sandbox, line_of,
    type_of, user_message,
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

#[track_caller]
fn assert_observed_window(window: Window, used: f64, resets_at: i64) {
    assert!(window.observed_at.is_some(), "{window:?}");
    assert_eq!(
        Window {
            observed_at: None,
            ..window
        },
        Window::new(used, resets_at)
    );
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
    let starts =
        Sessions::new(&sandbox.state, "claude").recent_starts(harness_switch::clock::now());
    let starts: Vec<_> = starts
        .iter()
        .map(|(id, &count)| (id.as_str(), count))
        .collect();
    assert_eq!(
        starts,
        [("acctA", 1), ("acctB", 1)],
        "the next pick counts both starts"
    );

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
    let binding = harness_switch::sessions::Sessions::new(&sandbox.state, "claude")
        .get(SESSION)
        .expect("session bound");
    assert_eq!(binding.account.as_str(), "acctB");
}

#[test]
fn a_running_session_stays_off_an_account_that_the_config_has_closed_since() {
    for (homes, options) in [
        (&["acctA"][..], ""),
        (
            &["acctA", "acctB"],
            "[claude.accounts.acctB]\ncordon = true",
        ),
        (
            &["acctA", "acctB"],
            "[claude.accounts.acctB]\nends_at = 2020-01-01",
        ),
        (&["acctA", "acctB"], "[claude.accounts"),
    ] {
        let sandbox = Sandbox::new("closed-since");
        sandbox.write_config(&["acctA", "acctB"]);
        let mut host = start(&sandbox);
        host.read_until_type("result");

        sandbox.write_config(homes);
        let config = std::fs::read_to_string(&sandbox.config).expect("config");
        sandbox.write_raw_config(&format!("{config}{options}\n"));
        let limit = [REJECTED, ASSISTANT_LIMIT, RESULT_LIMIT].map(line_of);
        sandbox.set_script("acctA", &limit);
        host.send(&user_message("more"));
        host.read_until_type("result");
        let text = result_text(&host.finish().0);
        assert!(text.contains("hit your weekly limit"), "{options}: {text}");
        assert_eq!(sandbox.fake_note("acctB.args"), "", "{options}");
    }
}

#[test]
fn a_running_session_moves_to_an_account_added_since_once_that_is_signed_in() {
    let sandbox = Sandbox::new("added-since");
    sandbox.write_config(&["acctA"]);
    sandbox.set_behavior("acctA", "limited");
    let mut host = start(&sandbox);
    host.read_until_type("result");

    sandbox.write_config(&["acctA", "acctB"]);
    let config = std::fs::read_to_string(&sandbox.config).expect("config");
    let login_open = sandbox.home_of("login-open");
    let homes = format!("homes = ['{}', ", login_open.display());
    sandbox.write_raw_config(&config.replace("homes = [", &homes));
    host.send(&user_message("more"));
    host.read_until_type("result");
    assert_eq!(result_text(&host.finish().0), "ok from acctB");
    assert_eq!(sandbox.fake_note("login-open.args"), "");
}

/// Both wordings, and the lines around them, as Claude Code 2.1.356 prints them.
const PAST_DUE: &str = "Claude Code can't use your Claude subscription, usually because a payment is past due · Pay or renew at <billing page>";
const PLAN_ENDED: &str = "Claude Code can't use your Claude subscription, usually because your plan has ended or a payment is past due · Pay or renew at <billing page>";

fn unpaid(text: &str) -> [String; 2] {
    let codes = r#""api_error_status":403,"api_error_code":"oauth_not_allowed_for_organization","api_error_type":"permission_error""#;
    [
        format!(
            r#"{{"type":"assistant","message":{{"content":[{{"type":"text","text":"{text}"}}]}},"error":"oauth_org_not_allowed","is_api_error_message":true,{codes}}}"#
        ),
        format!(
            r#"{{"duration_api_ms":0,"is_error":true,"subtype":"success",{codes},"result":"{text}","type":"result"}}"#
        ),
    ]
}

fn billing_turn(sandbox: &Sandbox) -> Vec<String> {
    let mut host = start(sandbox);
    host.read_until_type("result");
    let (lines, status) = host.finish();
    assert!(status.success());
    lines
}

/// Starts a session that last ran on `acctA` and says which account answered.
fn billing_turn_of_acct_a(sandbox: &Sandbox) -> String {
    Sessions::new(&sandbox.state, "claude")
        .bind(
            SESSION,
            &AccountId::new("acctA"),
            harness_switch::clock::now(),
        )
        .expect("bind A");
    result_text(&billing_turn(sandbox))
}

#[test]
fn billing_suspension_moves_the_session_and_expires_without_a_probe() {
    for text in [PAST_DUE, PLAN_ENDED] {
        let sandbox = Sandbox::new("billing");
        sandbox.write_config(&["acctA", "acctB"]);
        let errors = unpaid(text);
        sandbox.set_script("acctA", &errors);
        let before = harness_switch::clock::now();
        let lines = billing_turn(&sandbox);
        assert_eq!(result_text(&lines), "ok from acctB");
        assert!(!lines.iter().any(|line| line.contains(text)));
        assert!(sandbox.fake_note("acctB.args").contains("--resume"));
        let until = sandbox.usage_of("acctA").blocked_until.expect("cooldown");
        let now = harness_switch::clock::now();
        assert!((before + 3600..=now + 3600).contains(&until));

        // Another session is still bound to A. Even after payment it must skip A until expiry.
        let paid = r#"{"type":"result","is_error":false,"result":"paid"}"#;
        sandbox.set_script("acctA", &[paid.to_owned()]);
        assert_eq!(billing_turn_of_acct_a(&sandbox), "ok from acctB");
        end_wait(&sandbox);
        assert_eq!(billing_turn_of_acct_a(&sandbox), "paid");

        // If payment fails again and B is unavailable, surface the original pair once.
        end_wait(&sandbox);
        sandbox.seed("acctB", &[], Some(FAR));
        sandbox.set_script("acctA", &errors);
        let lines = billing_turn(&sandbox);
        assert!(lines.ends_with(&errors));
        assert_eq!(sandbox.decision_log().matches("no-account-left").count(), 1);
        assert!(
            sandbox
                .usage_of("acctA")
                .blocked_until
                .is_some_and(|end| end > now)
        );
    }
}

/// Lets the time pass until `acctA` can be picked again.
fn end_wait(sandbox: &Sandbox) {
    let file = sandbox.store().file(&AccountId::new("acctA"));
    let state = std::fs::read_to_string(&file).expect("state");
    let past = harness_switch::clock::now() - 1;
    let mut state: Value = serde_json::from_str(&state).expect("json");
    state["blocked_until"] = past.into();
    if state["unpaid"].is_object() {
        state["unpaid"]["until"] = past.into();
    }
    std::fs::write(&file, state.to_string()).expect("write state");
}

#[test]
fn one_start_tests_an_unpaid_account_and_the_wait_grows_while_it_fails() {
    let sandbox = Sandbox::new("billing-retry");
    sandbox.write_config(&["acctA", "acctB"]);
    sandbox.set_script("acctA", &unpaid(PAST_DUE));
    for hours in [1, 2, 4, 4] {
        let before = harness_switch::clock::now();
        assert_eq!(billing_turn_of_acct_a(&sandbox), "ok from acctB");
        let until = sandbox.usage_of("acctA").blocked_until.expect("a wait");
        let now = harness_switch::clock::now();
        let wait = hours * 3600;
        assert!(
            (before + wait..=now + wait).contains(&until),
            "{hours} h: {}",
            until - now
        );
        end_wait(&sandbox);
    }

    // The test has said nothing yet, so the next start stays away.
    let paid = r#"{"type":"result","is_error":false,"result":"paid"}"#.to_owned();
    sandbox.set_script("acctA", std::slice::from_ref(&paid));
    assert_eq!(billing_turn_of_acct_a(&sandbox), "paid");
    assert_eq!(billing_turn_of_acct_a(&sandbox), "ok from acctB");

    // Claude Code reports usage only for an account that can serve.
    end_wait(&sandbox);
    let usage = line_of(include_str!("../fixtures/rate_limit_warning.json"));
    sandbox.set_script("acctA", &[usage, paid]);
    for _ in 0..2 {
        assert_eq!(billing_turn_of_acct_a(&sandbox), "paid");
    }
    sandbox.set_script("acctA", &unpaid(PAST_DUE));
    let before = harness_switch::clock::now();
    assert_eq!(billing_turn_of_acct_a(&sandbox), "ok from acctB");
    let until = sandbox.usage_of("acctA").blocked_until.expect("a wait");
    assert!(until <= harness_switch::clock::now() + 3600 && until >= before + 3600);
}

/// `acctA` has waited as an unpaid account and is the first pick again. Storm control sends no start away from it.
fn after_the_wait(name: &str) -> Sandbox {
    let sandbox = Sandbox::new(name);
    sandbox.write_config(&["acctA", "acctB"]);
    let config = std::fs::read_to_string(&sandbox.config).expect("config");
    let options =
        "strategy = 'fill-first'\nprime_idle_windows = false\nstorm_starts_per_minute = 0\n";
    sandbox.write_raw_config(&format!("{config}{options}"));
    sandbox.set_script("acctA", &unpaid(PLAN_ENDED));
    assert_eq!(result_text(&billing_turn(&sandbox)), "ok from acctB");
    end_wait(&sandbox);
    sandbox
}

/// Starts Claude Code as an app does to read usage, models or commands. A prompt can still follow.
fn open(sandbox: &Sandbox) -> Host {
    let mut command = sandbox.wrapper(&[]);
    let args = sandbox.stream_args().into_iter();
    command.args(args.filter(|arg| !arg.starts_with("--session-id")));
    let mut host = Host::start(command);
    host.send(&line_of(INITIALIZE));
    host.read_until_type("control_response");
    host
}

fn ask(mut host: Host) -> Vec<String> {
    host.send(&user_message("hi"));
    host.read_until_type("result");
    host.finish().0
}

#[test]
fn a_status_check_leaves_the_test_of_an_unpaid_account_to_the_next_chat() {
    let sandbox = after_the_wait("billing-status-check");
    let paid = r#"{"type":"result","is_error":false,"result":"paid"}"#;
    sandbox.set_script("acctA", &[paid.to_owned()]);
    for _ in 0..2 {
        let check = open(&sandbox);
        assert_eq!(result_text(&ask(open(&sandbox))), "ok from acctB");
        check.finish();
    }
    assert_eq!(result_text(&ask(open(&sandbox))), "paid");
    assert_eq!(result_text(&ask(open(&sandbox))), "ok from acctB");
}

#[test]
fn of_the_starts_at_one_moment_one_tests_an_unpaid_account_and_moves_once() {
    let sandbox = after_the_wait("billing-burst");
    let earlier = sandbox.decision_log().len();
    let gate = std::sync::Barrier::new(4);
    let turns: Vec<_> = std::thread::scope(|scope| {
        let chats: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    gate.wait();
                    let host = open(&sandbox);
                    // Every one has picked before any has a prompt.
                    gate.wait();
                    ask(host)
                })
            })
            .collect();
        let chats = chats.into_iter();
        chats.map(|chat| chat.join().expect("a chat")).collect()
    });
    for lines in turns {
        assert_eq!(result_text(&lines), "ok from acctB");
        assert_eq!(count_type(&lines, "result"), 1, "{lines:#?}");
    }
    let log = sandbox.decision_log().split_off(earlier);
    for once in [
        " pick account=acctA ",
        " unpaid account=acctA ",
        " switch from=acctA to=acctB ",
    ] {
        assert_eq!(log.matches(once).count(), 1, "{once}: {log}");
    }
    let until = sandbox.usage_of("acctA").blocked_until.expect("a wait");
    assert!(until > harness_switch::clock::now() + 7_100, "{until}");
}

/// Claude Code 2.1.356 reports a 429 without usage headers like this, with no window and no reset time.
#[test]
fn a_temporary_429_in_the_test_of_an_unpaid_account_leaves_its_mark_and_wait() {
    let sandbox = after_the_wait("billing-429");
    let busy = [
        r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","isUsingOverage":false}}"#,
        r#"{"type":"result","is_error":true,"api_error_status":429,"result":"busy"}"#,
    ];
    sandbox.set_script("acctA", &busy.map(str::to_owned));
    assert_eq!(result_text(&ask(open(&sandbox))), "busy");
    assert_eq!(result_text(&ask(open(&sandbox))), "ok from acctB");

    end_wait(&sandbox);
    sandbox.set_script("acctA", &unpaid(PLAN_ENDED));
    assert_eq!(result_text(&ask(open(&sandbox))), "ok from acctB");
    let unpaid = sandbox.usage_of("acctA").unpaid.expect("still unpaid");
    assert_eq!(unpaid.wait, 7_200);
}

/// The events of a 429 and of an answer are those of Claude Code 2.1.356 when the provider sends no usage headers.
const BUSY: [&str; 3] = [
    r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","isUsingOverage":false}}"#,
    r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"busy"}]},"error":"rate_limit","is_api_error_message":true,"api_error_status":429}"#,
    r#"{"type":"result","subtype":"success","is_error":true,"api_error_status":429,"result":"busy"}"#,
];
const NO_USAGE: [&str; 2] = [
    r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","isUsingOverage":false}}"#,
    r#"{"type":"result","subtype":"success","is_error":false,"result":"no usage"}"#,
];

/// An answer with usage headers.
fn paid() -> [String; 2] {
    [
        format!(
            r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"allowed","resetsAt":{FAR},"rateLimitType":"five_hour","isUsingOverage":false,"unifiedWindows":{{"five_hour":{{"utilization":0.1,"resetsAt":{FAR},"status":"allowed"}}}}}}}}"#
        ),
        r#"{"type":"result","subtype":"success","is_error":false,"result":"paid"}"#.to_owned(),
    ]
}

const STREAM_OUTPUT: &[&str] = &["--output-format", "stream-json", "--verbose"];
const VERBOSE_JSON: &[&str] = &["--output-format", "json", "--verbose"];
const JSON: &[&str] = &["--output-format", "json"];

fn turn_verbose_on(sandbox: &Sandbox) {
    std::fs::write(sandbox.home.join(".claude.json"), r#"{"verbose": true}"#).expect("write");
}

fn print_as(sandbox: &Sandbox, format: &[&str]) -> std::process::Command {
    let mut command = sandbox.wrapper(&[]);
    command.args(["claude", "-p", "hi"]).args(format);
    command.stdout(std::process::Stdio::piped());
    command
}

/// What the CLI prints for `events`, byte for byte. `JSON` stands for the format with verbose output from the settings.
fn printed(events: &[String], format: &[&str]) -> String {
    let init = r#"{"type":"system","subtype":"init","session_id":"""#;
    match format != STREAM_OUTPUT {
        true => format!("[{init}}},{}]\n", events.join(",")),
        false => format!("{init},\"model\":\"fake\"}}\n{}\n", events.join("\n")),
    }
}

#[test]
fn after_a_temporary_429_only_a_print_run_that_reports_usage_brings_an_unpaid_account_back() {
    for (name, format) in [
        ("billing-print-stream", STREAM_OUTPUT),
        ("billing-print-json", VERBOSE_JSON),
        ("billing-print-settings", JSON),
    ] {
        let sandbox = after_the_wait(name);
        if format == JSON {
            turn_verbose_on(&sandbox);
        }
        let run = |events: &[String]| {
            sandbox.set_script("acctA", events);
            let output = print_as(&sandbox, format).output().expect("run");
            let stdout = String::from_utf8(output.stdout).expect("utf-8");
            assert_eq!(stdout, printed(events, format), "{name}");
            output.status.code()
        };
        for (events, code) in [(&BUSY[..], 1), (&NO_USAGE[..], 0)] {
            let marked = sandbox.usage_of("acctA").unpaid;
            assert!(marked.is_some());
            let events: Vec<_> = events.iter().map(|&event| event.to_owned()).collect();
            assert_eq!(run(&events), Some(code), "{name}");
            let usage = sandbox.usage_of("acctA");
            assert_eq!(usage.unpaid, marked, "{name}: {events:?}");
            assert!(usage.blocked_until.is_some(), "{name}: {events:?}");
            assert_eq!(result_text(&ask(open(&sandbox))), "ok from acctB", "{name}");
            end_wait(&sandbox);
        }

        assert_eq!(run(&paid()), Some(0), "{name}");
        let usage = sandbox.usage_of("acctA");
        assert_eq!((usage.unpaid, usage.blocked_until), (None, None), "{name}");
        assert_eq!(result_text(&ask(open(&sandbox))), "paid", "{name}");
    }
}

/// Its one result reports no usage, so it neither ends nor lengthens a wait.
#[test]
fn a_json_print_run_without_verbose_output_is_passed_on_unread() {
    let sandbox = after_the_wait("billing-print-plain");
    for (events, code) in [
        (BUSY.map(str::to_owned).to_vec(), 1),
        (paid().to_vec(), 0),
        (unpaid(PLAN_ENDED).to_vec(), 1),
    ] {
        let marked = sandbox.usage_of("acctA").unpaid;
        sandbox.set_script("acctA", &events);
        let output = print_as(&sandbox, JSON).output().expect("run");
        let result = events.last().expect("a result");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("{result}\n")
        );
        assert_eq!(output.status.code(), Some(code), "{result}");
        let after = sandbox.usage_of("acctA");
        assert_eq!(after.unpaid, marked, "{result}");
        assert!(after.blocked_until.is_some(), "{result}");
        end_wait(&sandbox);
    }
}

/// Only then does harness-switch learn the session's id, unless the start names it.
#[test]
fn a_verbose_json_print_run_counts_for_its_session_when_it_ends() {
    for (name, format, verbose_in_settings, counts) in [
        ("json-session-flag", VERBOSE_JSON, false, true),
        ("json-session-settings", JSON, true, true),
        ("json-session-plain", JSON, false, false),
    ] {
        let sandbox = Sandbox::new(name);
        sandbox.write_config(&["acctA"]);
        if verbose_in_settings {
            turn_verbose_on(&sandbox);
        }
        let init = format!(r#"{{"type":"system","subtype":"init","session_id":"{SESSION}"}}"#);
        let [_, result] = NO_USAGE.map(str::to_owned);
        sandbox.set_script("acctA", &[init, result]);
        let seen_at = || {
            let binding = Sessions::new(&sandbox.state, "claude").get(SESSION);
            binding.map(|binding| binding.seen_at)
        };
        assert!(print_as(&sandbox, format).status().expect("run").success());
        assert_eq!(seen_at().is_some(), counts, "{name}");

        let old = harness_switch::clock::now() - 1_000;
        let sessions = Sessions::new(&sandbox.state, "claude");
        let bind = sessions.bind(SESSION, &AccountId::new("acctA"), old);
        bind.expect("bind");
        let mut named = print_as(&sandbox, format);
        assert!(
            named
                .args(["--resume", SESSION])
                .status()
                .expect("run")
                .success()
        );
        assert!(
            seen_at() > Some(old),
            "{name}: a start that names it counts"
        );
    }
}

/// Claude Code can answer from what another account cached, so an answer proves neither a sign-in nor a payment.
#[test]
fn a_usage_answer_brings_back_neither_a_signed_out_nor_an_unpaid_account() {
    let sandbox = Sandbox::new("usage-answer-signed-out");
    sandbox.write_config(&["acctA"]);
    let (id, now) = (AccountId::new("acctA"), harness_switch::clock::now());
    sandbox.store().unpaid(&id, now).expect("unpaid");
    sandbox.store().sign_out(&id, now).expect("sign out");
    let before = sandbox.usage_of("acctA");
    assert!(before.unpaid.is_some() && before.signed_out_at.is_some());
    cache_usage(&sandbox, &line_of(USAGE));
    usage_on(&sandbox, "acctA");
    assert_eq!(sandbox.usage_of("acctA"), before);
}

/// An unpaid account that is also signed out waits on after the sign-in, and one start tests it then.
#[test]
fn a_new_sign_in_leaves_the_wait_of_an_unpaid_account_as_it_was() {
    let sandbox = after_the_wait("billing-signed-out");
    let (id, now) = (AccountId::new("acctA"), harness_switch::clock::now());
    sandbox.store().sign_out(&id, now).expect("sign out");
    assert_eq!(billing_turn_of_acct_a(&sandbox), "ok from acctB");

    sandbox.store().sign_in(&id, now).expect("sign in");
    assert_eq!(billing_turn_of_acct_a(&sandbox), "ok from acctB");
    let log = sandbox.decision_log();
    assert_eq!(log.matches(" unpaid account=acctA ").count(), 2, "{log}");
    let unpaid = sandbox.usage_of("acctA").unpaid.expect("still unpaid");
    assert_eq!(unpaid.wait, 7_200);
}

/// A 403 for a conversation from another organization has another code. That account can serve other conversations.
#[test]
fn only_an_unpaid_error_result_switches_accounts() {
    let unpaid = "oauth_not_allowed_for_organization";
    for (status, error, code, expected) in [
        (403, true, "another_code", PLAN_ENDED),
        (403, false, unpaid, PLAN_ENDED),
        (500, true, unpaid, PLAN_ENDED),
        (403, true, unpaid, "ok from acctB"),
    ] {
        let sandbox = Sandbox::new("billing-result");
        sandbox.write_config(&["acctA", "acctB"]);
        sandbox.set_script("acctA", &[format!(
            r#"{{"type":"result","is_error":{error},"api_error_status":{status},"api_error_code":"{code}","result":"{PLAN_ENDED}"}}"#
        )]);
        assert_eq!(
            result_text(&billing_turn(&sandbox)),
            expected,
            "{status} {code}"
        );
        assert_eq!(
            sandbox.usage_of("acctA").blocked_until.is_some(),
            expected == "ok from acctB"
        );
    }
}

#[test]
fn a_host_line_sent_after_a_switch_reaches_the_new_account() {
    let sandbox = Sandbox::new("after-switch");
    sandbox.write_config(&["acctA", "acctB"]);
    sandbox.set_behavior("acctA", "limited");
    let mut host = start(&sandbox);
    host.read_until_type("result");
    let again = user_message("Reply with just: again");
    host.send(&again);
    host.read_until_type("result");
    let (lines, status) = host.finish();
    assert_eq!(status.code(), Some(0));
    assert_eq!(count_type(&lines, "result"), 2, "{lines:#?}");
    assert_eq!(
        sandbox.fake_note("acctB.stdin").lines().last(),
        Some(again.as_str())
    );
}

fn control_request(id: &str, request: &Value) -> String {
    serde_json::json!({"type": "control_request", "request_id": id, "request": request}).to_string()
}

fn owner(sandbox: &Sandbox) -> String {
    let binding = Sessions::new(&sandbox.state, "claude").get(SESSION);
    binding.expect("session bound").account.to_string()
}

fn comes_true(test: impl Fn() -> bool) -> bool {
    (0..1000).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(10));
        test()
    })
}

/// Starts a session on the user's own account, sends `history`, and returns once a limit has the switch to `acctB`
/// under way, right after the lines in `shown`. The first start on an added account asks the CLI for its version, so the
/// switch waits until the returned file exists.
fn held_switch(sandbox: &Sandbox, history: &[String], shown: &[String]) -> (Host, PathBuf) {
    let own = sandbox.home.join(".claude");
    sandbox.write_config(&[own.to_str().expect("utf-8"), "acctB"]);
    let limit = [REJECTED, ASSISTANT_LIMIT, RESULT_LIMIT].map(line_of);
    sandbox.set_script(".claude", &[shown, &limit].concat());
    let gate = sandbox.root.join("version");
    let mut command = sandbox.wrapper(&[]);
    command
        .args(sandbox.stream_args())
        .env("FAKE_VERSION_GATE", &gate);
    let mut host = Host::start(command);
    for request in history {
        host.send(request);
        host.read_until_type("control_response");
    }
    host.send(&user_message("Reply with just: ok"));
    assert!(
        comes_true(|| gate.with_extension("asked").exists()),
        "{}",
        sandbox.decision_log()
    );
    (host, gate.with_extension("open"))
}

#[test]
fn a_host_line_sent_during_a_switch_reaches_the_new_account() {
    let sandbox = Sandbox::new("during-switch");
    let (mut host, open) = held_switch(&sandbox, &[], &[]);
    let late = user_message("Reply with just: late");
    host.send(&late);
    std::fs::write(open, "").expect("let the switch go on");
    host.read_until_type("result");
    host.read_until_type("result");
    host.finish();
    let b_stdin = sandbox.fake_note("acctB.stdin");
    assert_eq!(b_stdin.lines().last(), Some(late.as_str()), "{b_stdin}");
    assert!(!sandbox.fake_note(".claude.stdin").contains(&late));
}

#[test]
fn a_host_line_the_old_cli_has_only_the_start_of_goes_to_the_new_account_once() {
    fn mode(id: &str, note: &str) -> String {
        let mode =
            serde_json::json!({"subtype": "set_permission_mode", "mode": "plan", "note": note});
        control_request(id, &mode)
    }
    fn large_mode(note: &str) -> String {
        mode("large", note)
    }
    fn large_interrupt(note: &str) -> String {
        control_request(
            "large",
            &serde_json::json!({"subtype": "interrupt", "note": note}),
        )
    }
    // One byte more than the old CLI reads at once and its pipe then holds, so only the last byte is missing.
    let length = if cfg!(windows) { 12288 } else { 8192 } + 65536 + 1;
    for line in [
        user_message as fn(&str) -> String,
        large_mode,
        large_interrupt,
    ] {
        let large = line(&"x".repeat(length - 1 - line("").len()));
        let after = mode("after", "");
        let sandbox = Sandbox::new("partway");
        sandbox.write_config(&["acctA", "acctB"]);
        sandbox.set_behavior("acctA", "partway");
        let mut host = start(&sandbox);
        assert!(comes_true(|| {
            sandbox.fake_note("acctA.stdin").lines().count() == 2
        }));
        host.send(&large);
        host.send(&after);
        // A process the old CLI left behind still holds its stdin, and nothing waits for it.
        host.read_until("the answer to `after`", |line| line.contains(r#""after""#));
        let b_stdin = sandbox.fake_note("acctB.stdin");
        let sent: Vec<_> = b_stdin
            .lines()
            .filter(|line| *line == large || *line == after)
            .map(str::len)
            .collect();
        assert_eq!(sent, [large.len(), after.len()]);

        std::fs::write(sandbox.fake_dir.join("drain"), "").expect("let the process read");
        let left = sandbox.fake_dir.join("acctA.left");
        assert!(comes_true(|| left.exists()), "the old stdin is still open");
        assert!(!sandbox.fake_note("acctA.left").contains('\n'));
        let (lines, status) = host.finish();
        assert_eq!(status.code(), Some(0));
        let answers = lines
            .iter()
            .filter(|line| type_of(line) == "control_response");
        let expected = if large.contains(r#""large""#) { 3 } else { 2 };
        assert_eq!(answers.count(), expected, "{lines:#?}");
    }
}

/// Windows reports each write from a thread of its own, so a CLI can act on a line before the wrapper knows that it has it.
#[test]
fn a_line_whose_write_is_reported_late_reaches_no_second_account() {
    // The line in question is the message itself, or a request that comes while its turn runs.
    for request in [None, Some("rewind_files"), Some("interrupt")] {
        let sandbox = Sandbox::new("late-report");
        sandbox.write_config(&["acctA", "acctB"]);
        let behavior = request.map_or("limited", |_| "interrupted");
        sandbox.set_behavior("acctA", behavior);
        let held = sandbox.root.join("held");
        let hold = || std::fs::write(&held, "").expect("hold the next report back");
        let errors = sandbox.root.join("stderr");
        let mut command = sandbox.wrapper(&[]);
        command
            .args(sandbox.stream_args())
            .env("HARNESS_SWITCH_TEST_HELD_REPORT", &held)
            .stderr(std::fs::File::create(&errors).expect("stderr file"));
        let mut host = Host::start(command);
        let message = user_message("Reply with just: ok");
        if request.is_none() {
            hold();
        }
        host.send(&message);
        if let Some(subtype) = request {
            assert!(comes_true(|| {
                sandbox.fake_note("acctA.stdin").contains(&message)
            }));
            hold();
            let request = serde_json::json!({"subtype": subtype});
            host.send(&control_request("second", &request));
        }
        host.read_until_type("result");
        std::fs::remove_file(&held).expect("let the reports go on");
        let (lines, status) = host.finish();

        assert_eq!(status.code(), Some(0));
        let b_stdin = sandbox.fake_note("acctB.stdin");
        let sent: Vec<_> = b_stdin
            .lines()
            .map(|line| parsed(line)["message"]["content"].clone())
            .collect();
        // The host stopped that turn, so it goes on nowhere.
        let expected: &[_] = match request {
            Some("interrupt") => &[],
            _ => &["continue"],
        };
        assert_eq!(sent, expected, "{request:?}: {b_stdin}");
        assert_eq!(count_type(&lines, "result"), 1, "{lines:#?}");
        let answers = count_type(&lines, "control_response");
        assert_eq!(answers, usize::from(request.is_some()), "{lines:#?}");
        // A request gets an answer of its own. Only stderr can tell of a message.
        let stderr = std::fs::read_to_string(&errors).expect("stderr");
        let told = stderr.contains("check its outcome before you repeat it");
        assert_eq!(told, cfg!(windows) && request.is_none(), "{stderr}");
        assert!(!stderr.contains("acct"), "{stderr}");
    }
}

/// The id is 1,000 digits long and comes back in the answer, so 300 requests overfill the pipes both ways.
fn long_settings(ids: std::ops::Range<usize>) -> Vec<String> {
    let high =
        serde_json::json!({"subtype": "apply_flag_settings", "settings": {"effortLevel": "high"}});
    ids.map(|id| control_request(&format!("{id:01000}"), &high))
        .collect()
}

#[test]
fn a_replay_cut_off_by_a_second_switch_ends_no_line_in_the_old_pipe() {
    let sandbox = Sandbox::new("cut-replay");
    sandbox.write_config(&["acctA", "acctB", "acctC"]);
    sandbox.set_behavior("acctA", "limited");
    sandbox.set_behavior("acctB", "stuck");
    let mut command = sandbox.wrapper(&[]);
    command.args(sandbox.stream_args());
    let mut host = Host::start(command);
    // It is longer than the old pipe holds, and its end is near enough to be in a write that waits at the second switch.
    let note = "x".repeat(96 << 10);
    let long = serde_json::json!({"subtype": "set_permission_mode", "mode": "plan", "note": note});
    let long = control_request("long", &long);
    let mut setup = vec![line_of(INITIALIZE), long.clone()];
    setup.extend(long_settings(0..1));
    for request in &setup {
        host.send(request);
        host.read_until_type("control_response");
    }
    host.send(&user_message("Reply with just: ok"));
    // A process that acctB left behind still holds its stdin, and nothing waits for it.
    host.read_until_type("result");
    assert_eq!(result_text(&host.seen), "ok from acctC");
    let c_stdin = sandbox.fake_note("acctC.stdin");
    let lines: Vec<_> = c_stdin.lines().collect();
    assert_eq!(lines[..setup.len()], setup);
    assert_eq!(lines.len(), setup.len() + 1);

    std::fs::write(sandbox.fake_dir.join("drain"), "").expect("let the process read");
    let left = sandbox.fake_dir.join("acctB.left");
    assert!(comes_true(|| left.exists()), "the old stdin is still open");
    let left = sandbox.fake_note("acctB.left");
    // So the old pipe has a part of that one line, whatever it holds, and nothing ended the line later.
    assert!(!left.is_empty() && long.contains(&left), "{}", left.len());
    let (lines, status) = host.finish();
    assert_eq!(status.code(), Some(0));
    assert_eq!(count_type(&lines, "control_response"), setup.len());
}

#[test]
fn a_switch_and_the_host_can_each_send_more_than_the_pipes_hold() {
    let sandbox = Sandbox::new("long-replay");
    let (mut host, open) = held_switch(&sandbox, &long_settings(0..300), &[]);
    let mut late = long_settings(300..600);
    late.push(user_message("late"));
    host.send_all_and_close(late);
    std::fs::write(open, "").expect("let the switch go on");
    host.read_until_type("result");
    host.read_until_type("result");
    let (lines, status) = host.wait();

    assert_eq!(status.code(), Some(0));
    let id = |id: &Value| id.as_str().and_then(|id| id.parse::<usize>().ok());
    let answered: Vec<_> = lines
        .iter()
        .filter(|line| type_of(line) == "control_response")
        .map(|line| id(&parsed(line)["response"]["request_id"]))
        .collect();
    assert_eq!(answered, (0..600).map(Some).collect::<Vec<_>>());
    let b_stdin = sandbox.fake_note("acctB.stdin");
    let (requests, turns): (Vec<_>, Vec<_>) = b_stdin
        .lines()
        .map(parsed)
        .enumerate()
        .partition(|(_, line)| line["type"] == "control_request");
    let requests: Vec<_> = requests
        .iter()
        .map(|(_, line)| id(&line["request_id"]))
        .collect();
    assert_eq!(requests, (0..600).map(Some).collect::<Vec<_>>());
    let turns: Vec<_> = turns
        .iter()
        .map(|(at, line)| (*at, line["message"]["content"].as_str()))
        .collect();
    assert_eq!(turns, [(300, Some("continue")), (601, Some("late"))]);
}

#[test]
fn requests_open_at_a_switch_are_answered_by_the_new_account() {
    let sandbox = Sandbox::new("open-request");
    sandbox.write_config(&["acctA", "acctB"]);
    sandbox.set_behavior("acctA", "limited");
    let mut command = sandbox.wrapper(&[]);
    command.args(sandbox.stream_args());
    let mut host = Host::start(command);
    host.send(&line_of(INITIALIZE));
    // The old account answers only the second one.
    for id in ["open-1", "answered", "open-2"] {
        let mode = serde_json::json!({"subtype": "set_permission_mode", "mode": "plan"});
        host.send(&control_request(id, &mode));
    }
    host.send(&user_message("Reply with just: ok"));
    host.read_until_type("result");
    let (lines, _) = host.finish();
    let answered: Vec<_> = lines
        .iter()
        .filter(|line| type_of(line) == "control_response")
        .map(|line| parsed(line)["response"]["request_id"].clone())
        .collect();
    assert_eq!(
        answered,
        ["zm3zhbwdpx", "answered", "open-1", "open-2"],
        "{lines:#?}"
    );
    let b_stdin = sandbox.fake_note("acctB.stdin");
    let replayed: Vec<_> = b_stdin
        .lines()
        .map(|line| parsed(line)["request_id"].clone())
        .collect();
    assert_eq!(
        replayed,
        [
            "zm3zhbwdpx".into(),
            "open-1".into(),
            "answered".into(),
            "open-2".into(),
            Value::Null
        ],
        "{b_stdin}"
    );
}

#[test]
fn an_ordinary_request_open_at_a_switch_gets_one_error_and_runs_on_no_other_account() {
    for (next, code) in [("ok", 0), ("missing", 1)] {
        let sandbox = Sandbox::new("open-ordinary");
        sandbox.write_config(&["acctA", "acctB"]);
        sandbox.set_behavior("acctA", "limited");
        sandbox.set_behavior("acctB", next);
        let mut command = sandbox.wrapper(&[]);
        command.args(sandbox.stream_args());
        let mut host = Host::start(command);
        host.send(&line_of(INITIALIZE));
        host.read_until_type("control_response");
        let interrupt = control_request("open", &serde_json::json!({"subtype": "interrupt"}));
        host.send(&interrupt);
        host.send(&user_message("Reply with just: ok"));
        host.read_until_type("control_response");
        let (lines, status) = host.finish();

        assert_eq!(status.code(), Some(code), "{lines:#?}");
        let answers: Vec<_> = lines
            .iter()
            .filter(|line| type_of(line) == "control_response")
            .collect();
        assert_eq!(answers.len(), 2, "{lines:#?}");
        let answer = &parsed(answers[1])["response"];
        assert_eq!(answer["request_id"], "open");
        assert_eq!(answer["subtype"], "error");
        assert!(sandbox.fake_note("acctA.stdin").contains(&interrupt));
        assert!(!sandbox.fake_note("acctB.stdin").contains("interrupt"));
    }
}

#[test]
fn a_turn_the_host_interrupts_goes_on_on_no_other_account() {
    for behavior in ["interrupted", "confirming"] {
        let sandbox = Sandbox::new(behavior);
        sandbox.write_config(&["acctA", "acctB"]);
        sandbox.set_behavior("acctA", behavior);
        let mut host = start(&sandbox);
        host.read_until_type("system");
        let interrupt = serde_json::json!({"subtype": "interrupt"});
        host.send(&control_request("stop", &interrupt));
        let (lines, status) = host.finish();

        assert!(status.success(), "{lines:#?}");
        let end = result_text(&[line_of(RESULT_LIMIT)]);
        assert_eq!(result_text(&lines), end, "{behavior}: {lines:#?}");
        assert_eq!(count_type(&lines, "result"), 1, "{lines:#?}");
        let answers = lines.iter().map(|line| parsed(line)["response"].clone());
        let answers: Vec<_> = answers.filter(|a| a["request_id"] == "stop").collect();
        assert_eq!(answers.len(), 1, "{lines:#?}");
        assert_eq!(answers[0]["subtype"], "success");
        assert_eq!(sandbox.fake_note("acctB.stdin"), "");
    }
}

#[test]
fn the_host_gets_each_answer_once_from_an_account_that_repeats_its_answers() {
    let sandbox = Sandbox::new("repeated-answers");
    sandbox.write_config(&["acctA", "acctB"]);
    sandbox.set_behavior("acctA", "limited");
    sandbox.set_behavior("acctB", "repeating");
    let mut command = sandbox.wrapper(&[]);
    command.args(sandbox.stream_args());
    let mut host = Host::start(command);
    host.send(&line_of(INITIALIZE));
    host.read_until_type("control_response");
    // The host may use an id again once it has the answer.
    let again = |settings: Value| {
        let request = serde_json::json!({"subtype": "apply_flag_settings", "settings": settings});
        control_request("again", &request)
    };
    for settings in [
        serde_json::json!({"effortLevel": "low"}),
        serde_json::json!({"language": "english"}),
    ] {
        host.send(&again(settings));
        host.read_until_type("control_response");
    }
    // The old account never answers this one.
    let mode = serde_json::json!({"subtype": "set_permission_mode", "mode": "plan"});
    host.send(&control_request("open", &mode));
    host.send(&user_message("Reply with just: ok"));
    host.read_until_type("result");
    host.send(&again(serde_json::json!({"effortLevel": "high"})));
    host.read_until_type("control_response");
    let (lines, _) = host.finish();

    let answered: Vec<_> = lines
        .iter()
        .filter(|line| type_of(line) == "control_response")
        .map(|line| parsed(line)["response"]["request_id"].clone())
        .collect();
    assert_eq!(
        answered,
        ["zm3zhbwdpx", "again", "again", "open", "again"],
        "{lines:#?}"
    );
    let b_stdin = sandbox.fake_note("acctB.stdin");
    let requests: Vec<_> = b_stdin
        .lines()
        .map(|line| parsed(line)["request"]["subtype"].clone())
        .collect();
    assert_eq!(
        requests,
        [
            "initialize".into(),
            "apply_flag_settings".into(),
            "apply_flag_settings".into(),
            "set_permission_mode".into(),
            Value::Null,
            "apply_flag_settings".into()
        ],
        "{b_stdin}"
    );
}

#[test]
fn an_unrelated_request_with_a_used_id_changes_no_setting() {
    // Every account that is `refusing` leaves the MCP server out.
    for (setting, behavior) in [
        (
            serde_json::json!({"subtype": "set_permission_mode", "mode": "plan"}),
            "ok",
        ),
        (
            serde_json::json!({"subtype": "set_model", "model": "sonnet"}),
            "ok",
        ),
        (
            serde_json::json!({"subtype": "mcp_set_servers", "servers": {"docs": {}}}),
            "refusing",
        ),
    ] {
        // The CLI refuses the first one and accepts the second one.
        for unrelated in ["unknown", "interrupt"] {
            let sandbox = Sandbox::new("used-id");
            let accounts = ["acctA", "acctB", "acctC"];
            sandbox.write_config(&accounts);
            let limit = [REJECTED, ASSISTANT_LIMIT, RESULT_LIMIT].map(line_of);
            sandbox.set_script("acctA", &limit);
            for account in accounts {
                sandbox.set_behavior(account, behavior);
            }
            let mut command = sandbox.wrapper(&[]);
            command.args(sandbox.stream_args());
            let mut host = Host::start(command);
            let setting = control_request("used", &setting);
            for request in [&line_of(INITIALIZE), &setting] {
                host.send(request);
                host.read_until_type("control_response");
            }
            host.send(&user_message("one"));
            host.read_until_type("result");
            host.send(&control_request(
                "used",
                &serde_json::json!({"subtype": unrelated}),
            ));
            host.read_until_type("control_response");
            sandbox.set_script("acctB", &limit);
            host.send(&user_message("two"));
            host.read_until_type("result");
            let (lines, status) = host.finish();

            assert_eq!(status.code(), Some(0), "{lines:#?}");
            assert_eq!(result_text(&lines), "ok from acctC");
            assert_eq!(count_type(&lines, "control_response"), 3, "{lines:#?}");
            let c_stdin = sandbox.fake_note("acctC.stdin");
            let requests: Vec<_> = c_stdin
                .lines()
                .filter(|line| type_of(line) == "control_request")
                .collect();
            assert_eq!(requests, [line_of(INITIALIZE), setting]);
            assert_eq!(owner(&sandbox), "acctC");
        }
    }
}

#[test]
fn an_account_one_model_used_up_takes_the_session_back_for_another_model() {
    let sandbox = Sandbox::new("model-limit");
    sandbox.write_config(&["acctA", "acctB"]);
    let limited = |window: &str| {
        [REJECTED, ASSISTANT_LIMIT, RESULT_LIMIT].map(|line| {
            line_of(line)
                .replace("seven_day", window)
                .replace("1796968800", &FAR.to_string())
        })
    };
    sandbox.set_script("acctA", &limited("seven_day_opus"));
    let mut host = start(&sandbox);
    host.read_until_type("result");
    assert_eq!(result_text(&host.seen), "ok from acctB");

    std::fs::remove_file(sandbox.fake_dir.join("acctA.script")).expect("lift the script");
    sandbox.set_script("acctB", &limited("seven_day"));
    let sonnet = serde_json::json!({"subtype": "set_model", "model": "sonnet"});
    host.send(&control_request("model", &sonnet));
    host.send(&user_message("Reply with just: two"));
    host.read_until_type("result");
    let (lines, _) = host.finish();
    assert_eq!(result_text(&lines), "ok from acctA");
}

#[test]
fn a_session_back_on_the_default_model_moves_to_an_account_open_to_every_model() {
    let cases = [
        (serde_json::json!({"subtype": "set_model"}), "acctC"),
        (
            serde_json::json!({"subtype": "apply_flag_settings", "settings": {"model": null}}),
            "acctC",
        ),
        (
            serde_json::json!({"subtype": "set_model", "model": "haiku"}),
            "acctB",
        ),
    ];
    for (request, expected) in cases {
        // The old account answers only the second one before its limit.
        for id in ["open", "answered"] {
            let sandbox = Sandbox::new("default-model");
            sandbox.write_config(&["acctA", "acctB", "acctC"]);
            sandbox.set_behavior("acctA", "limited");
            let used = |used| [("five_hour", used, FAR), ("seven_day", used, FAR)];
            sandbox.seed("acctB", &used(0.1), None);
            sandbox.seed("acctB", &[("seven_day_sonnet", 1.0, FAR)], None);
            sandbox.seed("acctC", &used(0.6), None);
            Sessions::new(&sandbox.state, "claude")
                .bind(
                    SESSION,
                    &AccountId::new("acctA"),
                    harness_switch::clock::now(),
                )
                .expect("bind");
            let mut command = sandbox.wrapper(&[]);
            command.args(sandbox.stream_args());
            let mut host = Host::start(command);
            host.send(&line_of(INITIALIZE));
            host.send(&control_request(id, &request));
            host.send(&user_message("Reply with just: ok"));
            host.read_until_type("result");
            let (lines, _) = host.finish();
            assert_eq!(
                result_text(&lines),
                format!("ok from {expected}"),
                "{id} {request}"
            );
        }
    }
}

#[test]
fn no_turn_runs_on_an_account_that_refuses_a_setting_the_old_one_took() {
    for request in [
        serde_json::json!({"subtype": "set_permission_mode", "mode": "plan"}),
        serde_json::json!({"subtype": "mcp_set_servers", "servers": {"docs": {}}}),
    ] {
        let sandbox = Sandbox::new("refused-setting");
        sandbox.write_config(&["acctA", "acctB"]);
        sandbox.set_behavior("acctA", "limited");
        sandbox.set_behavior("acctB", "refusing");
        let mut command = sandbox.wrapper(&[]);
        command.args(sandbox.stream_args());
        let mut host = Host::start(command);
        host.send(&line_of(INITIALIZE));
        host.send(&control_request("setting", &request));
        host.send(&user_message("Reply with just: ok"));
        host.read_until("the limit", |line| line == line_of(ASSISTANT_LIMIT));
        let (lines, status) = host.finish();
        assert_eq!(status.code(), Some(1));
        assert_eq!(count_type(&lines, "control_response"), 2, "{lines:#?}");
        assert_eq!(lines.last(), Some(&line_of(ASSISTANT_LIMIT)));
        let b_stdin = sandbox.fake_note("acctB.stdin");
        assert!(!b_stdin.contains(r#""type":"user""#), "{b_stdin}");
        assert_eq!(owner(&sandbox), "acctA");
    }
}

#[test]
fn a_turn_runs_only_on_a_model_the_new_account_has_room_for() {
    let model = |id: &str, model: Option<&str>| {
        control_request(
            id,
            &serde_json::json!({"subtype": "set_model", "model": model}),
        )
    };
    for before in [Some("opus"), None] {
        for refuses in [false, true] {
            let sandbox = Sandbox::new("open-model");
            sandbox.write_config(&["acctA", "acctB", "acctC"]);
            sandbox.set_behavior("acctA", "limited");
            sandbox.set_behavior("acctB", if refuses { "refusing" } else { "ok" });
            let used = |used| ("seven_day", used, FAR);
            sandbox.seed("acctB", &[used(0.1), ("seven_day_opus", 1.0, FAR)], None);
            sandbox.seed("acctC", &[used(0.6)], None);
            let mut command = sandbox.wrapper(&[]);
            command.args(sandbox.stream_args());
            let mut host = Host::start(command);
            host.send(&line_of(INITIALIZE));
            host.send(&model("before", before));
            // The old account never answers this one, so the new one decides which model the session is on.
            host.send(&model("open", Some("sonnet")));
            host.send(&user_message("Reply with just: ok"));
            host.read_until("the limit or a result", |line| {
                line == line_of(ASSISTANT_LIMIT) || type_of(line) == "result"
            });
            let (lines, status) = host.finish();
            assert_eq!(count_type(&lines, "control_response"), 3, "{lines:#?}");
            let b_stdin = sandbox.fake_note("acctB.stdin");
            let turns = b_stdin.lines().filter(|line| type_of(line) == "user");
            if refuses {
                assert_eq!(lines.last(), Some(&line_of(ASSISTANT_LIMIT)));
                assert_eq!((turns.count(), status.code()), (0, Some(1)));
                assert_eq!(owner(&sandbox), "acctA");
            } else {
                assert_eq!(result_text(&lines), "ok from acctB");
                assert_eq!((turns.count(), status.code()), (1, Some(0)));
                assert_eq!(owner(&sandbox), "acctB");
            }
        }
    }
}

#[test]
fn a_new_cli_gets_the_hosts_answers_before_anything_that_starts_a_turn() {
    let sandbox = Sandbox::new("asks-first");
    sandbox.set_behavior("acctB", "asking");
    let (mut host, open) = held_switch(&sandbox, &[line_of(INITIALIZE)], &[]);
    host.send(&user_message("Reply with just: late"));
    std::fs::write(open, "").expect("let the switch go on");
    host.read_until_type("control_request");
    host.send(r#"{"type":"control_response","response":{"subtype":"success","request_id":"cli","response":{}}}"#);
    host.read_until_type("result");
    host.read_until_type("result");
    host.finish();
    let b_stdin = sandbox.fake_note("acctB.stdin");
    let kinds: Vec<_> = b_stdin.lines().map(type_of).collect();
    assert_eq!(
        kinds,
        ["control_request", "control_response", "user", "user"],
        "{b_stdin}"
    );
}

/// Claude Code asks for a permission.
fn asks(id: &str) -> String {
    let input = serde_json::json!({"file_path": "/work/note.txt"});
    control_request(
        id,
        &serde_json::json!({"subtype": "can_use_tool", "tool_name": "Write", "input": input}),
    )
}

fn decides(id: &str, behavior: &str) -> String {
    let response = serde_json::json!({"behavior": behavior});
    serde_json::json!({"type": "control_response", "response": {
        "subtype": "success", "request_id": id, "response": response}})
    .to_string()
}

fn cancels(id: &str) -> String {
    serde_json::json!({"type": "control_cancel_request", "request_id": id}).to_string()
}

/// Reads up to the next question and returns the id the host has to answer it with.
fn question(host: &mut Host) -> String {
    host.read_until_type("control_request");
    let asked = host.seen.last().map(|line| parsed(line));
    let id = asked.map(|asked| asked["request_id"].clone());
    id.as_ref()
        .and_then(Value::as_str)
        .expect("an id")
        .to_owned()
}

/// Every line `account` got, with only the decision and its id for an answer to a question.
fn received(sandbox: &Sandbox, account: &str) -> Vec<String> {
    let stdin = sandbox.fake_note(&format!("{account}.stdin"));
    let lines = stdin.lines().map(parsed).map(|line| {
        let text = |value: &Value| value.as_str().unwrap_or("none").to_owned();
        let answer = &line["response"];
        match text(&line["type"]).as_str() {
            "control_request" => text(&line["request"]["subtype"]),
            "control_response" => {
                let behavior = text(&answer["response"]["behavior"]);
                format!("{behavior} {}", text(&answer["request_id"]))
            }
            kind => kind.to_owned(),
        }
    });
    lines.collect()
}

/// The question that `acctB` shows proves that `acctA` has stopped, so its answer is late in every run.
#[test]
fn a_permission_answer_reaches_only_the_process_that_asked_and_only_once() {
    let limit = [REJECTED, ASSISTANT_LIMIT, RESULT_LIMIT].map(line_of);
    for (old, new) in [("old", "new"), ("same", "same")] {
        for (stale, fresh) in [("allow", "deny"), ("deny", "allow")] {
            for old_first in [true, false] {
                let sandbox = Sandbox::new("late-permission");
                sandbox.write_config(&["acctA", "acctB"]);
                sandbox.set_script("acctA", &[&[asks(old)][..], &limit].concat());
                sandbox.set_script("acctB", &[asks(new)]);
                let mut host = start(&sandbox);
                let [first, second] = [question(&mut host), question(&mut host)];
                let mut answers = [decides(&first, stale), decides(&second, fresh)];
                if !old_first {
                    answers.reverse();
                }
                for answer in answers.iter().chain(&answers) {
                    host.send(answer);
                }
                let (lines, status) = host.finish();

                assert!(status.success(), "{lines:#?}");
                let only = format!("{fresh} {new}");
                assert_eq!(
                    received(&sandbox, "acctB"),
                    ["initialize", "user", only.as_str()],
                    "{old} then {new}, the old one {stale}, first: {old_first}"
                );
                assert_eq!(received(&sandbox, "acctA"), ["initialize", "user"]);
                assert_ne!(first, second);
                let at = |line: &str| lines.iter().position(|l| parsed(l) == parsed(line));
                let withdrawn = at(&cancels(&first));
                assert!(withdrawn.is_some(), "{lines:#?}");
                assert!(withdrawn < at(&asks(&second)), "{lines:#?}");
            }
        }
    }
}

#[test]
fn a_permission_answer_sent_during_a_switch_reaches_no_other_account() {
    let sandbox = Sandbox::new("permission-during-switch");
    sandbox.set_script("acctB", &[asks("same")]);
    let (mut host, open) = held_switch(&sandbox, &[], &[asks("same")]);
    let first = question(&mut host);
    host.send(&decides(&first, "allow"));
    std::fs::write(open, "").expect("let the switch go on");
    let second = question(&mut host);
    host.send(&decides(&second, "deny"));
    host.finish();

    assert_eq!(received(&sandbox, "acctB"), ["user", "deny same"]);
    assert_eq!(received(&sandbox, ".claude"), ["user"]);
    assert_ne!(first, second);
}

#[test]
fn an_answer_reaches_only_a_question_the_cli_still_waits_on() {
    let interrupt = control_request("stop", &serde_json::json!({"subtype": "interrupt"}));
    for (name, script, answers, expected) in [
        (
            "both open, the last one answered first",
            vec![asks("a"), asks("b")],
            [(1, "deny"), (0, "allow"), (1, "allow"), (0, "deny")],
            &["deny b", "allow a"][..],
        ),
        (
            "the first one cancelled, then another under its id",
            vec![asks("a"), cancels("a"), asks("a")],
            [(0, "allow"), (1, "deny"), (0, "allow"), (1, "allow")],
            &["deny a"],
        ),
        (
            "another under the id of one that got no answer",
            vec![asks("a"), asks("a")],
            [(0, "allow"), (0, "allow"), (1, "deny"), (1, "allow")],
            &["deny a"],
        ),
        (
            "both cancelled",
            vec![asks("a"), asks("b"), cancels("b"), cancels("a")],
            [(0, "allow"), (1, "allow"), (1, "deny"), (0, "deny")],
            &[],
        ),
    ] {
        let sandbox = Sandbox::new("open-question");
        sandbox.write_config(&["acctA"]);
        sandbox.set_script("acctA", &script);
        let mut host = start(&sandbox);
        let ids = [question(&mut host), question(&mut host)];
        if script.last() == Some(&cancels("a")) {
            host.read_until("the last cancellation", |line| {
                parsed(line) == parsed(&cancels(&ids[0]))
            });
        }
        host.send(&interrupt);
        host.read_until_type("control_response");
        for (at, behavior) in answers {
            host.send(&decides(&ids[at], behavior));
        }
        host.finish();

        let got = received(&sandbox, "acctA");
        assert_eq!(got[..3], ["initialize", "user", "interrupt"], "{name}");
        assert_eq!(got[3..], *expected, "{name}");
        assert_ne!(ids[0], ids[1], "{name}");
    }
}

#[test]
fn a_session_stays_when_no_other_account_can_start() {
    let sandbox = Sandbox::new("cannot-start");
    let [first, next] = ["ExamplePersonA", "ExamplePersonB"];
    sandbox.write_config(&[first, next]);
    sandbox.set_script(
        first,
        &[REJECTED, ASSISTANT_LIMIT, RESULT_LIMIT].map(line_of),
    );
    // The caller's own account gets the settings unread. An added one refuses them.
    let settings = sandbox.root.join("settings.json");
    std::fs::write(&settings, "[]").expect("settings");
    let mut command = sandbox.wrapper(&[]);
    let errors = std::fs::File::create(sandbox.fake_dir.join("stderr")).expect("stderr");
    command
        .args(sandbox.stream_args())
        .env("CLAUDE_CONFIG_DIR", sandbox.home_of(first))
        .arg("--settings")
        .arg(&settings)
        .stderr(errors);
    let mut host = Host::start(command);
    host.send(&line_of(INITIALIZE));
    host.send(&user_message("Reply with just: ok"));
    host.read_until_type("result");
    assert!(result_text(&host.seen).starts_with("You've hit your weekly limit"));

    std::fs::remove_file(sandbox.fake_dir.join(format!("{first}.script"))).expect("lift the limit");
    host.send(&user_message("Reply with just: two"));
    host.read_until_type("result");
    let (lines, status) = host.finish();
    assert_eq!(result_text(&lines), format!("ok from {first}"));
    assert_eq!(status.code(), Some(0));

    let stderr = sandbox.fake_note("stderr");
    assert!(
        stderr.contains("`--settings` must be a JSON object, inline or in a readable file"),
        "{stderr}"
    );
    assert!(!stderr.contains("ExamplePerson"), "{stderr}");
    let log = sandbox.decision_log();
    let skipped = format!("switch-skipped account={next} reason=cannot-start");
    assert!(log.contains(&skipped), "{log}");
}

#[test]
fn a_limit_on_a_fork_moves_the_fork_and_not_its_parent() {
    let sandbox = Sandbox::new("fork");
    sandbox.write_config(&["acctA", "acctB"]);
    sandbox.set_behavior("acctA", "early");
    let parent = "11111111-2222-4333-8444-555555555555";
    let mut args = sandbox.stream_args();
    args.retain(|arg| !arg.starts_with("--session-id"));
    let mut command = sandbox.wrapper(&[]);
    command
        .args(args)
        .args(["--resume", parent, "--fork-session"]);
    let mut host = Host::start(command);
    host.send(&user_message("Reply with just: ok"));
    host.read_until_type("result");
    host.finish();
    let b_args = sandbox.fake_note("acctB.args");
    assert!(
        b_args.ends_with(&format!("--resume\n{SESSION}")),
        "{b_args}"
    );
}

#[test]
fn a_later_turn_returns_to_an_account_whose_limit_lifted_and_never_cycles() {
    let sandbox = Sandbox::new("later-turn");
    sandbox.write_config(&["acctA", "acctB"]);
    sandbox.set_behavior("acctA", "limited");
    let mut host = start(&sandbox);
    host.read_until_type("result");
    assert_eq!(result_text(&host.seen), "ok from acctB");

    // A running fake reads its behavior once, so a later turn's limit comes from its script.
    let limited = [REJECTED, ASSISTANT_LIMIT, RESULT_LIMIT].map(line_of);
    sandbox.seed("acctA", &[], Some(harness_switch::clock::now() - 1));
    sandbox.set_behavior("acctA", "ok");
    sandbox.set_script("acctB", &limited);
    host.send(&user_message("Reply with just: two"));
    host.read_until_type("result");
    assert_eq!(result_text(&host.seen), "ok from acctA");

    sandbox.set_script("acctA", &limited);
    host.send(&user_message("Reply with just: three"));
    host.read_until_type("result");
    let (lines, status) = host.finish();
    assert_eq!(status.code(), Some(0));
    assert_eq!(
        result_text(&lines),
        "You've hit your weekly limit · resets Dec 11, 6am (UTC)"
    );

    let log = sandbox.decision_log();
    let switches: Vec<_> = log
        .lines()
        .filter_map(|line| line.split_once(" switch from=").map(|(_, rest)| rest))
        .map(|rest| rest.split(" session=").next().unwrap_or_default())
        .collect();
    assert_eq!(
        switches,
        ["acctA to=acctB", "acctB to=acctA", "acctA to=acctB"],
        "{log}"
    );
    assert_eq!(log.matches("no-account-left").count(), 1, "{log}");
    let a_stdin = sandbox.fake_note("acctA.stdin");
    assert_eq!(
        a_stdin.matches("Reply with just: ok").count(),
        1,
        "{a_stdin}"
    );
    assert!(!a_stdin.contains("Reply with just: two"), "{a_stdin}");
    assert_eq!(
        a_stdin.matches(r#""content":"continue""#).count(),
        1,
        "{a_stdin}"
    );
}

#[test]
fn a_resume_that_finds_no_conversation_ends_the_turn_with_the_limit() {
    let sandbox = Sandbox::new("missing-conversation");
    sandbox.write_config(&["acctA", "acctB"]);
    sandbox.set_behavior("acctA", "limited");
    sandbox.set_behavior("acctB", "missing");
    let mut command = sandbox.wrapper(&[]);
    let errors = std::fs::File::create(sandbox.fake_dir.join("stderr")).expect("stderr");
    command.args(sandbox.stream_args()).stderr(errors);
    let mut host = Host::start(command);
    host.send(&line_of(INITIALIZE));
    host.send(&user_message("Reply with just: ok"));
    host.read_until_type("assistant");
    let (lines, status) = host.finish();
    assert_eq!(status.code(), Some(1));
    assert!(lines.contains(&line_of(ASSISTANT_LIMIT)), "{lines:#?}");
    // Claude Code never says how much of a turn it did before the limit.
    let stderr = sandbox.fake_note("stderr");
    assert!(
        stderr.contains("check its outcome before you repeat it"),
        "{stderr}"
    );
    assert!(!stderr.contains("send"), "{stderr}");
    let log = sandbox.decision_log();
    assert!(
        log.contains(&format!("resume-failed account=acctB session={SESSION}")),
        "{log}"
    );
    assert_eq!(owner(&sandbox), "acctA");

    // While acctA is out, the next start is on acctB too and finds no conversation either.
    sandbox.seed("acctA", &[], Some(FAR));
    let mut command = sandbox.wrapper(&[]);
    let args = sandbox.stream_args();
    command
        .args(args.iter().filter(|arg| !arg.starts_with("--session-id")))
        .args(["--resume", SESSION]);
    let (_, status) = Host::start(command).finish();
    assert_eq!(status.code(), Some(1));
    assert_eq!(owner(&sandbox), "acctA");
}

#[test]
fn a_binding_a_cleanup_removed_comes_back_on_the_sessions_next_turn() {
    let sandbox = Sandbox::new("rebind");
    sandbox.write_config(&["acctA"]);
    let mut host = start(&sandbox);
    host.read_until_type("result");
    let sessions = Sessions::new(&sandbox.state, "claude");
    sessions.sweep(harness_switch::clock::now() + 31 * 86_400);
    assert_eq!(sessions.get(SESSION), None);
    host.send(&user_message("Reply with just: again"));
    host.read_until_type("result");
    let (_, status) = host.finish();
    assert_eq!(status.code(), Some(0));
    let binding = sessions.get(SESSION).expect("binding restored");
    assert_eq!(binding.account.as_str(), "acctA");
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

const FAR: i64 = 4_102_444_800;

#[test]
fn when_every_account_is_out_the_host_sees_the_soonest_reset_of_any_account() {
    let sandbox = Sandbox::new("all-out-soonest");
    sandbox.write_config(&["acctA", "acctB"]);
    let sooner = FAR - 19_800;
    sandbox.seed("acctB", &[("seven_day", 1.0, sooner)], Some(sooner));
    let printed: Vec<String> = [REJECTED, ASSISTANT_LIMIT, RESULT_LIMIT]
        .map(|fixture| {
            line_of(fixture)
                .replace("1796968800", &FAR.to_string())
                .replace("Dec 11, 6am", "Jan 1, 2100, 12am")
        })
        .to_vec();
    sandbox.set_script("acctA", &printed);
    let mut host = start(&sandbox);
    host.read_until_type("result");
    let (lines, _) = host.finish();

    let expected: Vec<String> = printed
        .iter()
        .map(|line| {
            line.replace(&FAR.to_string(), &sooner.to_string())
                .replace("Jan 1, 2100, 12am", "Dec 31, 2099, 6:30pm")
        })
        .collect();
    let at = lines
        .iter()
        .position(|line| type_of(line) == "rate_limit_event")
        .expect("the limit event");
    assert_eq!(lines[at..at + 3], expected, "{lines:#?}");
    assert!(sandbox.decision_log().contains("no-account-left"));
}

/// Both accounts run out while the CLI is about to start.
#[test]
fn a_json_print_run_without_verbose_output_keeps_the_reset_time_of_its_result() {
    let sandbox = Sandbox::new("all-out-plain-json");
    sandbox.write_config(&["acctA", "acctB"]);
    let result = line_of(RESULT_LIMIT).replace("Dec 11, 6am", "Jan 1, 2100, 12am");
    sandbox.set_script("acctA", std::slice::from_ref(&result));
    let gate = sandbox.root.join("version");
    let run = Running(
        print_as(&sandbox, JSON)
            .env("FAKE_VERSION_GATE", &gate)
            .spawn()
            .expect("run"),
    );
    assert!(comes_true(|| gate.with_extension("asked").exists()));
    let sooner = FAR - 19_800;
    sandbox.seed("acctA", &[("seven_day", 1.0, FAR)], Some(FAR));
    sandbox.seed("acctB", &[("seven_day", 1.0, sooner)], Some(sooner));
    std::fs::write(gate.with_extension("open"), "").expect("let the CLI start");
    let output = run.output();
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("{result}\n")
    );
    assert_eq!(output.status.code(), Some(1));
}

#[test]
fn rate_limit_events_show_the_pool_across_accounts() {
    let sandbox = Sandbox::new("pooled-usage");
    sandbox.write_config(&["acctA", "acctB"]);
    let week = FAR + 604_800;
    sandbox.seed("acctA", &[("seven_day", 0.1, week)], None);
    sandbox.seed(
        "acctB",
        &[
            ("five_hour", 0.6, FAR - 14_400),
            ("seven_day", 0.8, week + 3_600),
        ],
        None,
    );
    let event = |five_used: f64, five_reset: i64, week_used: f64| {
        format!(
            r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"allowed","unifiedWindows":{{"five_hour":{{"utilization":{five_used},"resetsAt":{five_reset},"status":"allowed"}},"seven_day":{{"utilization":{week_used},"resetsAt":{week},"status":"allowed"}}}}}},"session_id":"{SESSION}"}}"#
        )
    };
    let result = format!(
        r#"{{"type":"result","subtype":"success","is_error":false,"result":"ok","session_id":"{SESSION}"}}"#
    );
    sandbox.set_script("acctA", &[event(0.2, FAR, 0.4), result]);
    let mut host = start(&sandbox);
    host.read_until_type("result");
    let (lines, _) = host.finish();

    assert!(lines.contains(&event(0.4, FAR - 14_400, 0.6)), "{lines:#?}");
    assert!(sandbox.decision_log().contains("account=acctA"));
    assert_eq!(sandbox.usage_of("acctA").windows["five_hour"].used, 0.2);
}

const USAGE: &str = include_str!("../fixtures/usage_response.json");

/// Another account's answer: a five-hour window as well, and less of the week used.
fn other_usage() -> String {
    let session =
        r#"{"utilization":61,"resets_at":"2099-12-31T20:00:00+00:00","utilization_precise":60.2}"#;
    line_of(USAGE)
        .replace(r#""five_hour":null"#, &format!(r#""five_hour":{session}"#))
        .replace("80.3", "20.2")
        .replace("81", "21")
        .replace(
            r#""utilization":12,"utilization_precise":12"#,
            r#""utilization":32,"utilization_precise":32"#,
        )
        .replace(r#""percent":12"#, r#""percent":32"#)
        .replace(r#""percent_precise":12"#, r#""percent_precise":32"#)
        .replace("2100-01-01T00", "2100-01-02T00")
}

/// Asks for the usage on `account` and returns the answer's line.
fn usage_on(sandbox: &Sandbox, account: &str) -> String {
    let sessions = Sessions::new(&sandbox.state, "claude");
    let now = harness_switch::clock::now();
    let bound = sessions.bind(SESSION, &AccountId::new(account), now);
    bound.expect("bind the session");
    let mut command = sandbox.wrapper(&[]);
    command.args(sandbox.stream_args());
    let mut host = Host::start(command);
    host.send(&line_of(INITIALIZE));
    host.send(&get_usage());
    let (lines, _) = host.finish();
    assert!(!sandbox.fake_note(&format!("{account}.args")).is_empty());
    let answer = lines
        .iter()
        .find(|line| line.contains(r#""request_id":"u1""#));
    answer.expect("the usage answer").clone()
}

fn get_usage() -> String {
    control_request(
        "u1",
        &serde_json::json!({"subtype": "get_usage", "skip_behaviors": true}),
    )
}

fn rate_limits(answer: &str) -> Value {
    parsed(answer)["response"]["response"]["rate_limits"].take()
}

fn unix(rfc3339: &Value) -> i64 {
    let text = rfc3339.as_str().expect("a time").replace("+00:00", "Z");
    harness_switch::clock::parse_rfc3339_utc(&text).expect("RFC 3339")
}

#[test]
fn the_usage_answer_and_the_usage_event_show_the_same_pool() {
    let sandbox = Sandbox::new("usage-answer");
    sandbox.write_config(&["acctA", "acctB"]);
    sandbox.seed("acctA", &[("seven_day", 0.7, FAR)], None);
    let later = FAR + 86_400;
    sandbox.seed("acctB", &[("seven_day", 0.2, later)], None);
    std::fs::write(sandbox.fake_dir.join("acctA.usage"), USAGE).expect("usage");
    let event = format!(
        r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"allowed_warning","resetsAt":{FAR},"rateLimitType":"seven_day","utilization":0.8}},"session_id":"{SESSION}"}}"#
    );
    sandbox.set_script("acctA", &[event]);

    let mut command = sandbox.wrapper(&[]);
    command.args(sandbox.stream_args());
    let mut host = Host::start(command);
    host.send(&line_of(INITIALIZE));
    let before = ask_usage(&mut host, "before");
    let own = sandbox.usage_of("acctA").windows["seven_day"];
    host.send(&user_message("Reply with just: ok"));
    host.read_until_type("rate_limit_event");
    let event = parsed(host.seen.last().expect("the event"));
    let after = ask_usage(&mut host, "after");
    let (lines, _) = host.finish();

    let week = |answer: &Value| answer["response"]["response"]["rate_limits"]["seven_day"].clone();
    assert_eq!(own.used, 0.7, "the answer is no reading");
    assert_eq!(week(&before)["utilization"], 45, "{lines:#?}");
    let shown = &event["rate_limit_info"];
    assert_eq!(shown["utilization"], 0.5, "{lines:#?}");
    assert_eq!(week(&after)["utilization"], 50, "{lines:#?}");
    assert_eq!(unix(&week(&after)["resets_at"]), FAR);
    assert_eq!(shown["resetsAt"], FAR);
}

#[test]
fn the_usage_answer_is_the_same_on_every_account() {
    let sandbox = Sandbox::new("usage-any-account");
    sandbox.write_config(&["acctA", "acctB"]);
    std::fs::write(sandbox.fake_dir.join("acctA.usage"), USAGE).expect("usage");
    std::fs::write(sandbox.fake_dir.join("acctB.usage"), other_usage()).expect("usage");

    let of_a = [("seven_day", 0.8, FAR), ("seven_day_fable", 0.12, FAR)];
    sandbox.seed("acctA", &of_a, None);
    let later = FAR + 86_400;
    let of_b = [
        ("five_hour", 0.6, FAR - 14_400),
        ("seven_day", 0.2, later),
        ("seven_day_fable", 0.32, later),
    ];
    sandbox.seed("acctB", &of_b, None);
    let on_b = rate_limits(&usage_on(&sandbox, "acctB"));
    let on_a = rate_limits(&usage_on(&sandbox, "acctA"));
    let hosts_read = |limits: &Value| {
        ["five_hour", "seven_day", "model_scoped"].map(|part| {
            let windows = match &limits[part] {
                Value::Array(models) => models.clone(),
                window => vec![window.clone()],
            };
            let read = |window: &Value| (window["utilization"].clone(), unix(&window["resets_at"]));
            windows.iter().map(read).collect::<Vec<_>>()
        })
    };
    let expected = [
        // acctA has a week and no five hours, so it counts as unused in them.
        vec![(30.into(), FAR - 14_400)],
        vec![(50.into(), FAR)],
        vec![(22.into(), FAR)],
    ];
    assert_eq!(hosts_read(&on_b), expected);
    assert_eq!(hosts_read(&on_a), expected);
}

#[test]
fn the_usage_answer_is_full_when_no_account_can_take_work() {
    let sandbox = Sandbox::new("usage-full");
    sandbox.write_config(&["acctA", "acctB"]);
    std::fs::write(sandbox.fake_dir.join("acctB.usage"), USAGE).expect("usage");
    let spent_week = [("five_hour", 0.0, FAR - 14_400), ("seven_day", 1.0, FAR)];
    sandbox.seed("acctA", &spent_week, None);
    let first_free = FAR - 7_200;
    let spent_hours = [("five_hour", 1.0, first_free), ("seven_day", 0.0, FAR)];
    sandbox.seed("acctB", &spent_hours, None);

    let limits = rate_limits(&usage_on(&sandbox, "acctB"));
    assert_eq!(limits["five_hour"]["utilization"], 100);
    assert_eq!(unix(&limits["five_hour"]["resets_at"]), first_free);
    assert_eq!(limits["seven_day"]["utilization"], 50);
}

/// `acctA` has a 5-hour limit and a spent week, `acctB` only a week.
#[test]
fn the_five_hours_of_a_spent_account_are_not_full_beside_a_week_with_room() {
    let sandbox = Sandbox::new("usage-spent-week");
    sandbox.write_config(&["acctA", "acctB"]);
    std::fs::write(sandbox.fake_dir.join("acctB.usage"), USAGE).expect("usage");
    let spent_week = [("five_hour", 0.2, FAR - 14_400), ("seven_day", 1.0, FAR)];
    sandbox.seed("acctA", &spent_week, None);
    sandbox.seed("acctB", &[("seven_day", 0.1, FAR + 86_400)], None);
    let limits = rate_limits(&usage_on(&sandbox, "acctB"));
    assert_eq!(limits["five_hour"]["utilization"], 50);
    assert_eq!(unix(&limits["five_hour"]["resets_at"]), FAR);
    assert_eq!(limits["seven_day"]["utilization"], 55);

    let status = sandbox.wrapper(&[]).args(["status", "claude"]).output();
    let status = String::from_utf8(status.expect("run").stdout).expect("utf-8");
    for total in [
        "5 hours: 0% left of 100%, 1 account\n",
        "week: 90% left of 200%, 2 accounts\n",
    ] {
        assert!(status.contains(total), "{status}");
    }

    sandbox.write_config(&["acctA", "acctB", "acctC"]);
    let first_free = FAR - 7_200;
    let spent_hours = [("five_hour", 1.0, first_free), ("seven_day", 0.3, FAR)];
    sandbox.seed("acctC", &spent_hours, None);
    let limits = rate_limits(&usage_on(&sandbox, "acctB"));
    assert_eq!(limits["five_hour"]["utilization"], 67);
    assert_eq!(unix(&limits["five_hour"]["resets_at"]), first_free);
}

#[test]
fn a_rate_limit_event_that_spends_the_week_leaves_the_five_hours_half_used_beside_a_week_with_room()
{
    let sandbox = Sandbox::new("event-spent-week");
    sandbox.write_config(&["acctA", "acctB"]);
    let own = [("five_hour", 0.2, FAR - 14_400), ("seven_day", 0.5, FAR)];
    sandbox.seed("acctA", &own, None);
    sandbox.seed("acctB", &[("seven_day", 0.1, FAR + 86_400)], None);
    let event = |hours: f64, reset: i64, week: f64| {
        format!(
            r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"allowed","unifiedWindows":{{"five_hour":{{"utilization":{hours},"resetsAt":{reset},"status":"allowed"}},"seven_day":{{"utilization":{week},"resetsAt":{FAR},"status":"allowed"}}}}}},"session_id":"{SESSION}"}}"#
        )
    };
    let result = format!(
        r#"{{"type":"result","subtype":"success","is_error":false,"result":"ok","session_id":"{SESSION}"}}"#
    );
    sandbox.set_script("acctA", &[event(0.2, FAR - 14_400, 1.0), result]);
    let mut host = start(&sandbox);
    host.read_until_type("result");
    let (lines, _) = host.finish();
    assert!(lines.contains(&event(0.5, FAR, 0.55)), "{lines:#?}");
}

#[test]
fn a_usage_answer_behind_the_limit_reaches_the_host_once_and_is_no_reading() {
    let sandbox = Sandbox::new("usage-behind-limit");
    sandbox.write_config(&["acctA", "acctB"]);
    sandbox.set_behavior("acctA", "interrupted");
    std::fs::write(sandbox.fake_dir.join("acctA.usage"), USAGE).expect("usage");
    let mut host = start(&sandbox);
    host.send(&get_usage());
    host.read_until_type("result");
    let (lines, _) = host.finish();

    let is_answer = |line: &&String| line.contains(r#""request_id":"u1""#);
    let answers: Vec<_> = lines.iter().filter(is_answer).collect();
    assert_eq!(answers.len(), 1, "{lines:#?}");
    let limits = rate_limits(answers[0]);
    assert_eq!(windows_of(&limits)[1], serde_json::json!([]), "no reading");
    assert_eq!(result_text(&lines), "ok from acctB");
    let windows = sandbox.usage_of("acctA").windows;
    assert_eq!(windows.len(), 1);
    assert_observed_window(windows["seven_day"], 1.0, 1_796_968_800);
    assert_eq!(sandbox.usage_of("acctB").windows, [].into());
}

/// An answer Claude Code cached in the config folder, which every account shares, while another account ran.
fn cache_usage(sandbox: &Sandbox, answer: &str) {
    let config = sandbox.home.join(".claude");
    std::fs::create_dir_all(&config).expect("config folder");
    std::fs::write(config.join("usage-cache"), answer).expect("usage cache");
}

/// `acctA`'s week is nearly used up, and it has a Fable week.
fn cached_from_a() -> String {
    line_of(USAGE).replace("80.3", "98.6").replace("81", "99")
}

fn week_event(used: f64, resets_at: i64) -> String {
    format!(
        r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"allowed","resetsAt":{resets_at},"rateLimitType":"seven_day","utilization":{used}}},"session_id":"{SESSION}"}}"#
    )
}

fn ask_usage(host: &mut Host, id: &str) -> Value {
    host.send(&get_usage().replace("u1", id));
    let id = format!(r#""request_id":"{id}""#);
    host.read_until("the usage answer", |line| line.contains(&id));
    parsed(host.seen.last().expect("the answer"))
}

fn windows_of(limits: &Value) -> Value {
    let named = [
        "five_hour",
        "seven_day",
        "seven_day_opus",
        "seven_day_sonnet",
    ];
    let named = named.map(|name| limits[name]["utilization"].clone());
    let rows = |list: &str, key: &str| -> Vec<Value> {
        let rows = limits[list].as_array().expect("rows").iter();
        rows.map(|row| row[key].clone()).collect()
    };
    serde_json::json!([
        named,
        rows("limits", "percent"),
        rows("model_scoped", "utilization")
    ])
}

#[test]
fn cached_usage_of_another_account_is_neither_recorded_nor_shown() {
    let sandbox = Sandbox::new("usage-cached");
    sandbox.write_config(&["acctB", "acctA"]);
    cache_usage(&sandbox, &cached_from_a());
    sandbox.set_script("acctB", &[week_event(0.17, FAR + 86_400)]);
    let mut command = sandbox.wrapper(&[]);
    command.args(sandbox.stream_args());
    let mut host = Host::start(command);
    host.send(&line_of(INITIALIZE));

    let before = ask_usage(&mut host, "before");
    assert_eq!(
        sandbox.usage_of("acctB").windows,
        [].into(),
        "the answer names no account, so it is no reading"
    );
    host.send(&user_message("Reply with just: ok"));
    host.read_until_type("rate_limit_event");
    let after = ask_usage(&mut host, "after");
    host.finish();
    let windows = sandbox.usage_of("acctB").windows;
    assert_eq!(windows.len(), 1);
    assert_observed_window(windows["seven_day"], 0.17, FAR + 86_400);
    assert_eq!(sandbox.usage_of("acctA").windows, [].into());

    let none = Value::Null;
    let limits = |answer: &Value| answer["response"]["response"]["rate_limits"].clone();
    assert_eq!(
        windows_of(&limits(&before)),
        serde_json::json!([[none, none, none, none], [], []])
    );
    assert_eq!(
        windows_of(&limits(&after)),
        serde_json::json!([[none, 17, none, none], [17], []])
    );
    for mut answer in [before, after] {
        let limits = answer["response"]["response"]["rate_limits"].take();
        for field in ["extra_usage", "spend", "seven_day_breakdown"] {
            assert_eq!(limits[field], none, "{field}");
        }
        let mut cached = parsed(&cached_from_a());
        cached["response"]["response"]["rate_limits"] = none.clone();
        cached["response"]["request_id"] = answer["response"]["request_id"].clone();
        assert_eq!(answer, cached, "the rest of the answer is Claude Code's");
    }
}

#[test]
fn a_usage_answer_without_limits_shows_the_recorded_pool() {
    let unknown = r#"{"type":"control_response","response":{"subtype":"success","request_id":"u1","response":{"session":{"total_cost_usd":0},"subscription_type":null,"rate_limits_available":false,"rate_limits":null,"behaviors":null}}}"#;
    let sandbox = Sandbox::new("usage-null");
    sandbox.write_config(&["acctA", "acctB"]);
    cache_usage(&sandbox, unknown);
    assert_eq!(usage_on(&sandbox, "acctB"), unknown, "nothing to show");

    sandbox.seed("acctA", &[("seven_day", 0.51, FAR)], None);
    let of_b = [("seven_day", 0.17, FAR + 60), ("seven_day_fable", 0.4, FAR)];
    sandbox.seed("acctB", &of_b, None);
    let mut answer = parsed(&usage_on(&sandbox, "acctB"));
    let body = &mut answer["response"]["response"];
    let limits = body["rate_limits"].take();
    let none = Value::Null;
    assert_eq!(
        windows_of(&limits),
        serde_json::json!([[none, 34, none, none], [34, 40], [40]])
    );
    assert_eq!(unix(&limits["seven_day"]["resets_at"]), FAR);
    assert_eq!(body["rate_limits_available"].take(), true);
    let mut rest = parsed(unknown);
    rest["response"]["response"]["rate_limits_available"].take();
    assert_eq!(answer, rest);
}

/// The one account there is signs in from the config folder itself, as Claude Code does without harness-switch.
#[test]
fn a_usage_answer_with_no_other_account_is_the_clis_own() {
    let sandbox = Sandbox::new("usage-alone");
    let binary = crate::sandbox::fake_exe();
    sandbox.write_raw_config(&format!("[claude]\nbinary = '{}'\n", binary.display()));
    cache_usage(&sandbox, &line_of(USAGE));
    sandbox.seed("default", &[("seven_day", 0.5, FAR)], None);
    let mut command = sandbox.wrapper(&[]);
    command.args(sandbox.stream_args());
    let mut host = Host::start(command);
    host.send(&line_of(INITIALIZE));
    ask_usage(&mut host, "u1");
    assert_eq!(host.seen.last(), Some(&line_of(USAGE)));
    host.finish();
    let week = sandbox.usage_of("default").windows["seven_day"];
    assert_eq!(week.used, 0.5, "still no reading");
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

/// A print run without `--input-format stream-json`.
fn print_command(sandbox: &Sandbox) -> std::process::Command {
    let mut command = sandbox.wrapper(&[]);
    command.args(["claude", "-p", "hi", "--output-format", "stream-json"]);
    command.stdout(std::process::Stdio::piped());
    command
}

/// What a print run prints, and its exit code.
fn print_run(sandbox: &Sandbox) -> (Vec<String>, Option<i32>) {
    let output = print_command(sandbox).output().expect("run");
    let stdout = String::from_utf8(output.stdout).expect("utf-8");
    (
        stdout.lines().map(str::to_owned).collect(),
        output.status.code(),
    )
}

#[test]
fn a_print_run_with_stream_json_output_shows_the_pool_and_is_a_reading() {
    let sandbox = Sandbox::new("print-usage");
    sandbox.write_config(&["acctA", "acctB"]);
    sandbox.seed("acctA", &[("seven_day", 0.1, FAR)], None);
    sandbox.seed("acctB", &[("seven_day", 0.8, FAR + 3_600)], None);
    let event = |used: f64| {
        format!(
            r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"allowed","resetsAt":{FAR},"rateLimitType":"seven_day","utilization":{used}}},"session_id":"{SESSION}"}}"#
        )
    };
    let result = r#"{"type":"result","subtype":"success","result":"caf\u00e9"}"#.to_owned();
    let init = format!(r#"{{"type":"system","subtype":"init","session_id":"{SESSION}"}}"#);
    sandbox.set_script("acctA", &[init.clone(), event(0.4), result.clone()]);
    let (lines, code) = print_run(&sandbox);

    assert_eq!(code, Some(0));
    assert_eq!(lines[1..], [init, event(0.6), result]);
    assert_eq!(sandbox.usage_of("acctA").windows["seven_day"].used, 0.4);
    let bound = Sessions::new(&sandbox.state, "claude").get(SESSION);
    let account = bound.map(|binding| binding.account);
    assert_eq!(account, Some(AccountId::new("acctA")), "a resume goes back");
}

/// Nobody can ask a print run for the usage, so such an answer cannot be told to be this account's.
#[test]
fn a_usage_answer_in_a_print_run_is_no_reading_but_a_usage_event_beside_it_is() {
    let sandbox = Sandbox::new("print-usage-answer");
    sandbox.write_config(&["acctA", "acctB"]);
    sandbox.seed("acctA", &[("seven_day", 0.1, FAR)], None);
    sandbox.set_script("acctA", &[line_of(USAGE)]);
    let before = sandbox.usage_of("acctA");
    print_run(&sandbox);
    assert_eq!(sandbox.usage_of("acctA"), before);

    for (used, answer_first) in [(0.4, true), (0.5, false)] {
        let event = format!(
            r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"allowed","resetsAt":{FAR},"rateLimitType":"seven_day","utilization":{used}}},"session_id":"{SESSION}"}}"#
        );
        let mut script = [event, line_of(USAGE)];
        if answer_first {
            script.reverse();
        }
        sandbox.set_script("acctA", &script);
        print_run(&sandbox);
        let windows = sandbox.usage_of("acctA").windows;
        assert_eq!(windows.len(), 1, "{windows:?}");
        assert_eq!(windows["seven_day"].used, used);
    }
}

#[test]
fn an_open_week_in_a_print_run_lifts_only_its_weekly_block() {
    let sandbox = Sandbox::new("print-early-week");
    sandbox.write_config(&["acctA"]);
    let now = harness_switch::clock::now();
    let until = now + 3 * 86400;
    weekly_block(&sandbox, until, 1.0);
    sandbox.set_script("acctA", &[open_week(now).to_string()]);
    print_run(&sandbox);
    let after = sandbox.usage_of("acctA");
    assert_eq!(after.blocked_until, None);
    assert_observed_window(after.windows["seven_day"], 0.31, now + 5 * 86400);
    assert_eq!(after.windows["seven_day_sonnet"], Window::new(1.0, until));
}

#[test]
fn a_print_run_that_hits_the_limit_ends_with_it_and_the_next_one_uses_another_account() {
    let sandbox = Sandbox::new("print-limited");
    sandbox.write_config(&["acctA", "acctB"]);
    sandbox.set_behavior("acctA", "limited");
    let (lines, _) = print_run(&sandbox);
    assert_eq!(
        lines[1..],
        [REJECTED, ASSISTANT_LIMIT, RESULT_LIMIT].map(line_of)
    );
    assert!(sandbox.fake_note("acctB.args").is_empty(), "no second run");
    assert!(sandbox.usage_of("acctA").blocked_until.is_some());

    let (lines, _) = print_run(&sandbox);
    assert_eq!(result_text(&lines), "ok from acctB");
}

#[cfg(unix)]
#[test]
fn killing_a_print_run_kills_its_cli() {
    let sandbox = Sandbox::new("print-killed");
    sandbox.write_config(&["acctA"]);
    sandbox.set_behavior("acctA", "working");
    let mut host = Host::start(print_command(&sandbox));
    host.read_until("the CLI at work", |line| line == "working");
    host.kill_wrapper();
    assert!(sandbox.stops_working("acctA"), "the CLI works on alone");
}

/// Once the CLI has ended, a killed wrapper frees its pid, so by then nothing may be left that would kill that pid. A
/// process that holds the CLI's stdout can put off the end of the run for long.
#[cfg(unix)]
#[test]
fn no_watcher_outlasts_a_print_runs_cli_whose_stdout_is_still_held() {
    use std::time::Duration;
    let sandbox = Sandbox::new("print-outlived");
    sandbox.write_config(&["acctA"]);
    sandbox.set_behavior("acctA", "outlived");
    let mut host = Host::start(print_command(&sandbox));
    host.read_until_type("system");
    let cli = host.child_pid("hs-fake-cli");
    let within = |done: &dyn Fn() -> bool| {
        (0..300).any(|_| {
            std::thread::sleep(Duration::from_millis(10));
            done()
        })
    };

    std::fs::write(sandbox.fake_dir.join("end"), "").expect("let the CLI end");
    let ended = within(&|| {
        host.child_state(cli)
            .is_some_and(|state| state.starts_with('Z'))
    });
    let alone = within(&|| host.children().iter().all(|(pid, ..)| *pid == cli));
    std::fs::write(sandbox.fake_dir.join("drain"), "").expect("let the stdout go");

    assert!(ended, "the CLI's pid is not held until the run ends");
    assert!(alone, "a watcher still has the pid of a CLI that ended");
    let (_, status) = host.wait();
    assert_eq!(status.code(), Some(0));
}

/// A caller that ignores SIGCHLD passes that on. The system then frees a pid as soon as its process ends.
#[cfg(target_os = "linux")]
#[test]
fn a_print_run_keeps_its_ended_cli_when_the_caller_ignores_sigchld() {
    let sandbox = Sandbox::new("print-sigchld");
    sandbox.write_config(&["acctA"]);
    sandbox.set_behavior("acctA", "exit3");
    let ignoring = ["/usr/bin/env", "--ignore-signal=CHLD"];
    let mut command = sandbox.wrapper(&ignoring.map(Into::into));
    command.args(["claude", "-p", "hi", "--output-format", "stream-json"]);
    let output = command.output().expect("run");
    assert_eq!(output.status.code(), Some(3));
}

/// While the watcher can still kill the CLI's pid, no other process may get that pid. Linux needs no watcher.
#[cfg(all(unix, not(target_os = "linux")))]
#[test]
fn a_print_runs_cli_keeps_its_pid_until_the_watcher_lets_go() {
    use nix::sys::signal::{Signal, kill};
    use std::time::Duration;
    let sandbox = Sandbox::new("print-pid");
    sandbox.write_config(&["acctA"]);
    sandbox.set_behavior("acctA", "held");
    let mut host = Host::start(print_command(&sandbox));
    host.read_until_type("system");
    let watcher = host.child_pid("sh");
    let cli = host.child_pid("hs-fake-cli");

    kill(watcher, Signal::SIGSTOP).expect("hold the watcher");
    std::fs::write(sandbox.fake_dir.join("end"), "").expect("let the CLI end");
    let state = || host.child_state(cli);
    let ended = (0..1000).any(|_| {
        std::thread::sleep(Duration::from_millis(10));
        state().is_none_or(|state| state.starts_with('Z'))
    });
    std::thread::sleep(Duration::from_millis(300));
    let after = state();
    kill(watcher, Signal::SIGCONT).expect("let the watcher go on");

    assert!(ended, "the CLI goes on");
    assert!(after.is_some(), "the pid is free while the watcher has it");
    let (_, status) = host.wait();
    assert_eq!(status.code(), Some(0));
}

#[cfg(unix)]
#[test]
fn a_print_run_ends_by_the_signal_that_ended_its_cli() {
    use std::os::unix::process::ExitStatusExt;
    let sandbox = Sandbox::new("print-signal");
    sandbox.write_config(&["acctA"]);
    sandbox.set_behavior("acctA", "die");
    let output = print_command(&sandbox).output().expect("run");
    assert_eq!(output.status.signal(), Some(15));
}

#[test]
fn a_print_run_whose_stdout_is_closed_early_still_ends_as_its_cli_does() {
    let sandbox = Sandbox::new("print-closed");
    sandbox.write_config(&["acctA"]);
    sandbox.set_behavior("acctA", "exit3");
    let mut run = Running(print_command(&sandbox).spawn().expect("run"));
    drop(run.stdout.take());
    assert_eq!(run.wait().expect("wait").code(), Some(3));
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

/// As for a print run: with SIGCHLD ignored, the system would free the pid, which signals still go to, as the CLI ends.
#[cfg(target_os = "linux")]
#[test]
fn a_session_keeps_its_ended_cli_when_the_caller_ignores_sigchld() {
    let sandbox = Sandbox::new("session-sigchld");
    sandbox.write_config(&["acctA"]);
    sandbox.set_behavior("acctA", "exit3");
    let ignoring = ["/usr/bin/env", "--ignore-signal=CHLD"];
    let start = || {
        let mut command = sandbox.wrapper(&ignoring.map(Into::into));
        command.args(sandbox.stream_args());
        let mut host = Host::start(command);
        host.send(&line_of(INITIALIZE));
        host.send(&user_message("hi"));
        host
    };
    let mut host = start();
    host.read_until_type("result");
    let (_, status) = host.finish();
    assert_eq!(status.code(), Some(3));

    // A process that holds the CLI's stdout keeps the wrapper at work after the CLI has ended.
    sandbox.set_behavior("acctA", "outlived");
    let mut host = start();
    host.read_until_type("control_response");
    let cli = host.child_pid("hs-fake-cli");
    host.send_all_and_close(Vec::new());
    std::fs::write(sandbox.fake_dir.join("end"), "").expect("let the CLI end");
    let state = || host.child_state(cli);
    let ended = (0..300).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(10));
        state().is_none_or(|state| state.starts_with('Z'))
    });
    let after = state();
    std::fs::write(sandbox.fake_dir.join("drain"), "").expect("let the stdout go");
    assert!(ended, "the CLI goes on");
    assert!(after.is_some(), "another process can get the pid");
    let (_, status) = host.wait();
    assert_eq!(status.code(), Some(0));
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

#[cfg(unix)]
#[test]
fn a_limit_after_a_termination_signal_starts_no_other_account() {
    let sandbox = Sandbox::new("signal-limit");
    sandbox.write_config(&["acctA", "acctB"]);
    sandbox.set_behavior("acctA", "stopping");
    let mut host = start(&sandbox);
    host.read_until("the turn", |line| line.contains("ready"));
    host.terminate_wrapper();
    let (lines, status) = host.finish();

    assert_eq!(status.code(), Some(1), "{lines:#?}");
    assert_eq!(result_text(&lines), result_text(&[line_of(RESULT_LIMIT)]));
    assert_eq!(sandbox.fake_note("acctB.stdin"), "");
}

#[test]
fn the_callers_own_config_reaches_every_account() {
    let bot_flags = ["--setting-sources", "project", "--strict-mcp-config"];
    for (shape, config_dir, extra) in [
        ("bot", Some("bot-config"), &bot_flags[..]),
        ("t3", None, &[][..]),
        ("terminal", None, &[][..]),
    ] {
        let sandbox = Sandbox::new(&format!("caller-config-{shape}"));
        sandbox.write_config(&["acctA", "acctB"]);
        let config_dir = config_dir.map(|dir| sandbox.root.join(dir));
        let mut command = sandbox.wrapper(&[]);
        if let Some(dir) = &config_dir {
            command.env("CLAUDE_CONFIG_DIR", dir);
        }
        if shape == "terminal" {
            sandbox.seed("acctA", &[], Some(harness_switch::clock::now() + 3600));
            let output = command.args(["claude", "-p", "hi"]).output().expect("run");
            assert!(
                String::from_utf8_lossy(&output.stdout).starts_with("acct=acctB\n"),
                "{shape}"
            );
        } else {
            sandbox.set_behavior("acctA", "limited");
            command.args(sandbox.stream_args()).args(extra);
            if shape == "bot" {
                let settings = sandbox.root.join("bot-settings.json");
                std::fs::write(&settings, r#"{"fastMode":true}"#).expect("bot settings");
                command.arg("--settings").arg(settings);
            }
            let mut host = Host::start(command);
            host.send(&line_of(INITIALIZE));
            host.send(&user_message("Reply with just: ok"));
            host.read_until_type("result");
            let (lines, _) = host.finish();
            assert_eq!(result_text(&lines), "ok from acctB", "{shape}");
            let left =
                std::fs::read_dir(sandbox.state.join("private")).map_or(0, |dir| dir.count());
            assert_eq!(
                left, 0,
                "{shape}: a private settings copy outlives the session"
            );
        }
        let expected = config_dir.map_or_else(|| "unset".to_owned(), |d| d.display().to_string());
        let started: &[&str] = if shape == "terminal" {
            &["acctB"]
        } else {
            &["acctA", "acctB"]
        };
        for account in started {
            assert_eq!(
                sandbox.fake_note(&format!("{account}.config")),
                expected,
                "{shape} on {account}"
            );
            let args = sandbox.fake_note(&format!("{account}.args"));
            for flag in extra {
                assert!(args.lines().any(|arg| arg == *flag), "{shape}: {args}");
            }
        }
    }
}

pub(crate) fn weekly_block(sandbox: &Sandbox, until: i64, used: f64) {
    let file = sandbox.store().file(&AccountId::new("acctA"));
    std::fs::create_dir_all(file.parent().expect("state")).expect("state");
    let usage = serde_json::json!({
        "windows": {
            "seven_day": {"used": used, "resets_at": until},
            "seven_day_sonnet": {"used": 1.0, "resets_at": until}
        },
        "blocked_until": until, "updated_at": harness_switch::clock::now() - 60
    });
    std::fs::write(file, usage.to_string()).expect("weekly block");
}

fn open_week(now: i64) -> Value {
    serde_json::json!({"type":"rate_limit_event","rate_limit_info":{
        "status":"allowed","resetsAt":now + 3600,"rateLimitType":"five_hour",
        "overageStatus":"rejected","overageDisabledReason":"org_level_disabled","isUsingOverage":false,
        "unifiedWindows":{
            "five_hour":{"utilization":0.02,"resetsAt":now + 3600,"status":"allowed"},
            "seven_day":{"utilization":0.31,"resetsAt":now + 5 * 86400,"status":"allowed"}
        }
    }})
}

#[test]
fn an_open_week_in_a_running_turn_lifts_only_its_weekly_block() {
    for used in [0.0, 1.0] {
        let sandbox = Sandbox::new("early-week");
        sandbox.write_config(&["acctA", "acctB"]);
        let mut command = sandbox.wrapper(&[]);
        command.args(sandbox.stream_args()).args([
            "--setting-sources",
            "project",
            "--strict-mcp-config",
        ]);
        let mut host = Host::start(command);
        host.send(&line_of(INITIALIZE));
        host.read_until_type("control_response");
        let now = harness_switch::clock::now();
        let until = now + 3 * 86400;
        weekly_block(&sandbox, until, used);
        sandbox.seed("acctB", &[("seven_day", 0.9, until)], None);
        let done = r#"{"type":"result","subtype":"success","is_error":false}"#;
        let mut script = Vec::new();
        if used == 0.0 {
            let mut short = open_week(now);
            short["rate_limit_info"]["unifiedWindows"]
                .as_object_mut()
                .expect("windows")
                .remove("seven_day");
            script.push(short.to_string());
        }
        script.extend([open_week(now).to_string(), done.into()]);
        sandbox.set_script("acctA", &script);
        let prompt = user_message("once");
        host.send(&prompt);
        host.read_until_type("result");
        let (lines, status) = host.finish();
        assert!(status.success());
        assert_eq!(lines.last().expect("result"), done);
        assert_eq!(
            sandbox.fake_note("acctA.stdin").lines().last(),
            Some(prompt.as_str())
        );
        assert_eq!(sandbox.fake_note("acctA.stdin").lines().count(), 2);
        assert!(sandbox.fake_note("acctB.args").is_empty());
        let sessions = Sessions::new(&sandbox.state, "claude");
        assert_eq!(
            sessions.get(SESSION).expect("bound").account.as_str(),
            "acctA"
        );
        let after = sandbox.usage_of("acctA");
        assert_eq!(after.blocked_until, None);
        assert_observed_window(after.windows["seven_day"], 0.31, now + 5 * 86400);
        assert_eq!(after.windows["seven_day_sonnet"], Window::new(1.0, until));
    }
}

#[test]
fn a_weekly_reading_updates_usage_during_an_unrelated_five_hour_block() {
    let sandbox = Sandbox::new("week-during-short-block");
    sandbox.write_config(&["acctA", "acctB"]);
    let mut command = sandbox.wrapper(&[]);
    command.args(sandbox.stream_args());
    let mut host = Host::start(command);
    host.send(&line_of(INITIALIZE));
    host.read_until_type("control_response");
    let now = harness_switch::clock::now();
    let until = now + 1800;
    let old_week = now + 3 * 86400;
    sandbox.seed(
        "acctA",
        &[
            ("five_hour", 1.0, until),
            ("seven_day", 0.1, old_week),
            ("seven_day_sonnet", 1.0, old_week),
        ],
        Some(until),
    );
    let before = sandbox.usage_of("acctA");
    sandbox.set_script("acctA", &[open_week(now).to_string()]);
    host.send(&user_message("once"));
    let (_, status) = host.finish();
    assert!(status.success());
    let after = sandbox.usage_of("acctA");
    assert_observed_window(after.windows["seven_day"], 0.31, now + 5 * 86400);
    assert_eq!(after.blocked_until, Some(until));
    assert_eq!(after.windows["five_hour"], before.windows["five_hour"]);
    assert_eq!(
        after.windows["seven_day_sonnet"],
        before.windows["seven_day_sonnet"]
    );
}

fn check_week(sandbox: &Sandbox) -> std::process::Command {
    let mut check = sandbox.wrapper(&[]);
    check.args(["check-week", "claude"]);
    check
}

fn check_answer(now: i64) -> String {
    use harness_switch::clock::rfc3339;
    line_of(USAGE)
        .replace("2099-12-30T17:32:27.971074+00:00", "AS_OF")
        .replace("2099-12-25T00:00:00+00:00", &rfc3339(now - 86400))
        .replace("2100-01-01T00:00:00+00:00", &rfc3339(now + 6 * 86400))
}

fn check_answer_without_breakdown(reset: i64) -> Value {
    let mut answer = parsed(&check_answer(reset - 6 * 86400));
    let limits = &mut answer["response"]["response"]["rate_limits"];
    limits["seven_day_breakdown"] = Value::Null;
    limits["seven_day"]["utilization"] = 0.into();
    limits["seven_day"]["utilization_precise"] = 0.into();
    limits["limits"][0]["percent"] = 0.into();
    limits["limits"][0]["percent_precise"] = 0.into();
    answer
}

#[test]
fn the_weekly_check_recovers_a_reset_with_a_null_breakdown() {
    let sandbox = Sandbox::new("null-week-breakdown");
    sandbox.write_config(&["acctA"]);
    let now = harness_switch::clock::now();
    let until = now + 2 * 86400;
    weekly_block(&sandbox, until, 1.0);
    let reset = now + 7 * 86400 - 30;
    std::fs::write(
        sandbox.fake_dir.join("acctA.usage"),
        check_answer_without_breakdown(reset).to_string(),
    )
    .expect("reply");

    assert!(check_week(&sandbox).status().expect("check").success());
    let after = sandbox.usage_of("acctA");
    assert_eq!(after.blocked_until, None);
    assert_observed_window(after.windows["seven_day"], 0.0, reset);
    assert_eq!(after.windows["seven_day_sonnet"], Window::new(1.0, until));
    assert!(
        sandbox
            .decision_log()
            .contains("weekly-reset account=acctA")
    );
}

#[test]
fn the_weekly_check_keeps_the_block_without_evidence_of_a_reset() {
    let sandbox = Sandbox::new("unproven-week-reset");
    sandbox.write_config(&["acctA"]);
    let now = harness_switch::clock::now();
    let until = now + 2 * 86400;
    weekly_block(&sandbox, until, 1.0);
    let before = sandbox.usage_of("acctA");
    let reset = now + 7 * 86400 - 30;
    let mut missing = check_answer_without_breakdown(reset);
    missing["response"]["response"]["rate_limits"]
        .as_object_mut()
        .expect("rate limits")
        .remove("seven_day_breakdown");
    let mut inconsistent = check_answer_without_breakdown(reset);
    inconsistent["response"]["response"]["rate_limits"]["limits"][0]["percent"] = 1.into();
    let mut extra_usage = check_answer_without_breakdown(reset);
    extra_usage["response"]["response"]["rate_limits"]["extra_usage"]["is_enabled"] = true.into();
    let file = sandbox.fake_dir.join("acctA.usage");
    for (case, answer) in [
        ("missing field", missing),
        ("same reset", check_answer_without_breakdown(until)),
        (
            "window started before the block",
            check_answer_without_breakdown(now + 7 * 86400 - 90),
        ),
        (
            "window starts in the future",
            check_answer_without_breakdown(now + 8 * 86400),
        ),
        ("inconsistent percentages", inconsistent),
        ("extra usage enabled", extra_usage),
    ] {
        std::fs::write(&file, answer.to_string()).expect("reply");
        assert!(check_week(&sandbox).status().expect("check").success());
        assert_eq!(sandbox.usage_of("acctA"), before, "{case}");
    }
    assert_eq!(sandbox.fake_note("acctA.checks").lines().count(), 6);
}

#[test]
fn the_weekly_check_waits_through_ui_invalidation_for_one_complete_reply() {
    let sandbox = Sandbox::new("week-stream");
    sandbox.write_config(&["acctA"]);
    let now = harness_switch::clock::now();
    weekly_block(&sandbox, now + 86400, 0.0);
    let before = sandbox.usage_of("acctA");
    let answer = check_answer(now);
    let notice = r#"{"type":"system","subtype":"ui_invalidate"}"#;
    let file = sandbox.fake_dir.join("acctA.usage");
    for (behavior, stream) in [
        ("no-reply", notice.to_owned()),
        ("truncated", format!("{notice}\n{answer}")),
        ("ok", format!("{notice}\n{answer}\n{answer}")),
        ("ok", format!("bad json\n{answer}")),
        ("ok", format!("{answer}\nbad json")),
        ("ok", format!("{}\n{answer}", answer.replace("u1", "other"))),
        (
            "ok",
            format!("{answer}\n{}", answer.replace("success", "error")),
        ),
        (
            "ok",
            format!("{}\n{answer}", r#"{"type":"system","subtype":"error"}"#),
        ),
        (
            "ok",
            format!("{}{answer}", format!("{notice}\n").repeat(7000)),
        ),
    ] {
        sandbox.set_behavior("acctA", behavior);
        std::fs::write(&file, stream).expect("stream");
        assert!(check_week(&sandbox).status().expect("check").success());
        assert_eq!(sandbox.usage_of("acctA"), before, "{behavior}");
    }
    sandbox.set_behavior("acctA", "invalidate");
    std::fs::write(file, answer).expect("reply");
    assert!(check_week(&sandbox).status().expect("check").success());
    let after = sandbox.usage_of("acctA");
    assert_eq!(after.blocked_until, None);
    assert_eq!(after.windows["seven_day"].resets_at, now + 6 * 86400);
}

#[test]
fn the_scheduled_check_uses_a_fresh_config_and_only_the_blocked_account() {
    let sandbox = Sandbox::new("idle-week");
    sandbox.write_config(&["acctA", "acctB"]);
    let now = harness_switch::clock::now();
    let until = now + 2 * 86400;
    weekly_block(&sandbox, until, 0.0);
    cache_usage(&sandbox, &cached_from_a());
    let file = sandbox.fake_dir.join("acctA.usage");
    let before = sandbox.usage_of("acctA");
    let answer = check_answer(now);
    for bad in [
        answer.replace("AS_OF", &harness_switch::clock::rfc3339(now - 1)),
        answer.replace("AS_OF", "missing"),
        answer.replace("80.3", "100"),
        answer.replace(
            r#""five_hour":null"#,
            r#""five_hour":{"utilization":100,"utilization_precise":100,"locked_reason":null}"#,
        ),
        answer.replace(r#""locked_reason":null"#, r#""locked_reason":"rejected""#),
        answer.replace(r#""total_cost_usd":0"#, r#""total_cost_usd":1"#),
        answer.replace("\"is_enabled\":false", "\"is_enabled\":true"),
        answer.replace("success", "error"),
        answer.replace("u1", "another"),
        "bad output".to_owned(),
    ] {
        std::fs::write(&file, bad).expect("bad answer");
        assert!(check_week(&sandbox).status().expect("check").success());
        assert_eq!(sandbox.usage_of("acctA"), before);
    }
    std::fs::write(&file, answer).expect("usage");
    sandbox.set_behavior("acctA", "exit1");
    assert!(check_week(&sandbox).status().expect("check").success());
    assert_eq!(sandbox.usage_of("acctA"), before);
    sandbox.set_behavior("acctA", "ok");
    let output = check_week(&sandbox).output().expect("check");
    assert!(output.status.success() && output.stdout.is_empty());
    let after = sandbox.usage_of("acctA");
    assert_eq!(after.blocked_until, None);
    assert_eq!(after.windows["seven_day"].resets_at, now + 6 * 86400);
    assert!((after.windows["seven_day"].used - 0.803).abs() < 1e-10);
    assert!(after.windows["seven_day"].observed_at.is_some());
    assert_eq!(after.windows["seven_day_sonnet"], Window::new(1.0, until));
    assert!(sandbox.fake_note("acctB.checks").is_empty());
    assert!(!sandbox.state.join("claude-sessions").exists());
    for line in sandbox.fake_note("acctA.checks").lines() {
        assert_eq!(parsed(line), parsed(&get_usage().replace("u1", "week")));
    }
}

fn waiting_check(sandbox: &Sandbox, now: i64) -> Running {
    sandbox.set_behavior("acctA", "wait");
    std::fs::write(sandbox.fake_dir.join("acctA.usage"), check_answer(now)).expect("answer");
    let mut first = Running(check_week(sandbox).spawn().expect("check"));
    let started = std::time::Instant::now();
    while sandbox.fake_note("acctA.checks").is_empty() {
        assert!(
            started.elapsed() < crate::sandbox::TIMEOUT
                && first.try_wait().expect("wait").is_none()
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    first
}

#[test]
fn the_weekly_check_cannot_follow_a_label_to_a_different_home() {
    let sandbox = Sandbox::new("changed-week-home");
    sandbox.write_config(&["acctA"]);
    let now = harness_switch::clock::now();
    weekly_block(&sandbox, now + 86400, 1.0);
    let before = sandbox.usage_of("acctA");
    let mut first = waiting_check(&sandbox, now);
    sandbox.write_config(&["other/acctA"]);
    std::fs::write(sandbox.fake_dir.join("release"), "").expect("release");
    assert!(first.wait().expect("wait").success());
    assert_eq!(sandbox.usage_of("acctA"), before);
}

#[test]
fn a_slow_weekly_check_neither_holds_chat_starts_nor_overwrites_a_new_limit() {
    let sandbox = Sandbox::new("raced-week");
    sandbox.write_config(&["acctA", "acctB"]);
    let now = harness_switch::clock::now();
    weekly_block(&sandbox, now + 86400, 1.0);
    let mut first = waiting_check(&sandbox, now);
    assert!(check_week(&sandbox).status().expect("overlap").success());
    let chats = [start(&sandbox), start(&sandbox)];
    for chat in chats {
        let (lines, status) = chat.finish();
        assert!(status.success());
        assert_eq!(result_text(&lines), "ok from acctB");
    }
    assert!(first.try_wait().expect("wait").is_none());
    assert_eq!(sandbox.fake_note("acctA.checks").lines().count(), 1);
    assert!(sandbox.fake_note("acctA.stdin").is_empty());
    weekly_block(&sandbox, now + 2 * 86400, 1.0);
    let newer = sandbox.usage_of("acctA");
    std::fs::write(sandbox.fake_dir.join("release"), "").expect("release");
    assert!(first.wait().expect("wait").success());
    assert_eq!(sandbox.usage_of("acctA"), newer);
    let sessions = Sessions::new(&sandbox.state, "claude");
    assert_eq!(
        sessions.get(SESSION).expect("binding").account.as_str(),
        "acctB"
    );
}

/// The fake CLIs that `wrapper` started, with those that they started.
#[cfg(unix)]
fn fake_clis(wrapper: u32) -> Vec<nix::unistd::Pid> {
    let all = crate::sandbox::processes();
    let mut family = vec![wrapper];
    let mut clis = Vec::new();
    while let Some(parent) = family.pop() {
        for child in all.iter().filter(|process| process.parent == parent) {
            family.push(child.pid.as_raw().unsigned_abs());
            if child.program == "hs-fake-cli" && !child.state.starts_with('Z') {
                clis.push(child.pid);
            }
        }
    }
    clis
}

/// Each case leaves a fake CLI waiting for something that a failed test no longer gives it.
#[cfg(unix)]
#[test]
fn a_test_that_panics_leaves_no_waiting_cli_and_no_folder_behind() {
    type Start = fn(&Sandbox) -> Running;
    fn stream(sandbox: &Sandbox, behavior: &str) -> Running {
        sandbox.set_behavior("acctA", behavior);
        let mut command = sandbox.wrapper(&[]);
        command.args(sandbox.stream_args());
        command.stdin(std::process::Stdio::piped());
        command.stdout(std::process::Stdio::null());
        let mut wrapper = Running(command.spawn().expect("run"));
        // `partway` waits for the start of the line after its turn.
        let input = [&line_of(INITIALIZE), &user_message("hi"), "more\n"].join("\n");
        let stdin = wrapper.stdin.as_mut().expect("stdin");
        std::io::Write::write_all(stdin, input.as_bytes()).expect("send");
        wrapper
    }
    let cases: [(&str, usize, Start); 7] = [
        ("a weekly check", 1, |sandbox| {
            let now = harness_switch::clock::now();
            weekly_block(sandbox, now + 86400, 1.0);
            waiting_check(sandbox, now)
        }),
        ("--version", 1, |sandbox| {
            let mut command = print_command(sandbox);
            command.env("FAKE_VERSION_GATE", sandbox.root.join("version"));
            Running(command.spawn().expect("run"))
        }),
        ("a login", 1, |sandbox| {
            let mut command = sandbox.wrapper(&[]);
            command.args(["account", "add", "claude", "acctB"]);
            command.env("FAKE_LOGIN_OPEN", "1");
            Running(command.spawn().expect("run"))
        }),
        ("held", 1, |sandbox| stream(sandbox, "held")),
        ("stopping", 1, |sandbox| stream(sandbox, "stopping")),
        ("partway", 2, |sandbox| stream(sandbox, "partway")),
        ("outlived", 2, |sandbox| stream(sandbox, "outlived")),
    ];
    for (case, count, start) in cases {
        let (mut root, mut clis) = (PathBuf::new(), Vec::new());
        let test = std::panic::AssertUnwindSafe(|| {
            let sandbox = Sandbox::new("panic-waiting");
            root.clone_from(&sandbox.root);
            sandbox.write_config(&["acctA"]);
            let wrapper = start(&sandbox);
            let started = std::time::Instant::now();
            // The CLI answers `--version` before it starts, so only one that stays is waiting.
            let mut before = Vec::new();
            while clis.len() != count || clis != before {
                assert!(
                    started.elapsed() < crate::sandbox::TIMEOUT,
                    "{case}: {clis:?}"
                );
                std::thread::sleep(std::time::Duration::from_millis(100));
                before = std::mem::replace(&mut clis, fake_clis(wrapper.id()));
            }
            std::panic::resume_unwind(Box::new("the test failed"));
        });
        let panic = std::panic::catch_unwind(test).expect_err("a panic");
        assert_eq!(panic.downcast_ref(), Some(&"the test failed"), "{case}");
        assert!(!root.exists(), "{case}: {} is left", root.display());
        let alive = || {
            let mut all = crate::sandbox::processes();
            all.retain(|process| clis.contains(&process.pid) && !process.state.starts_with('Z'));
            all.len()
        };
        let ended = (0..60).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            alive() == 0
        });
        assert!(ended, "{case}: {} of {clis:?} still wait", alive());
    }
}

#[test]
fn a_weekly_check_that_never_answers_leaves_the_block_in_place() {
    let sandbox = Sandbox::new("week-timeout");
    sandbox.write_config(&["acctA"]);
    weekly_block(&sandbox, harness_switch::clock::now() + 86400, 1.0);
    let before = sandbox.usage_of("acctA");
    sandbox.set_behavior("acctA", "wait");
    let started = std::time::Instant::now();
    let mut child = Running(check_week(&sandbox).spawn().expect("check"));
    loop {
        if let Some(status) = child.try_wait().expect("check") {
            assert!(status.success());
            break;
        }
        assert!(
            started.elapsed() < crate::sandbox::TIMEOUT,
            "check did not time out"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(sandbox.fake_note("acctA.checks").lines().count(), 1);
    assert_eq!(sandbox.usage_of("acctA"), before);
}

#[test]
fn a_refused_weekly_recovery_still_records_an_independent_model_limit() {
    for reset in [Value::Null, (harness_switch::clock::now() + 86400).into()] {
        let sandbox = Sandbox::new("week-model-limit");
        sandbox.write_config(&["acctA", "acctB"]);
        let mut command = sandbox.wrapper(&[]);
        command.args(sandbox.stream_args());
        let mut host = Host::start(command);
        host.send(&line_of(INITIALIZE));
        host.read_until_type("control_response");
        let now = harness_switch::clock::now();
        let until = now + 3 * 86400;
        weekly_block(&sandbox, until, 1.0);
        let mut event = open_week(now);
        let windows = &mut event["rate_limit_info"]["unifiedWindows"];
        if reset.is_null() {
            windows["seven_day"]["status"] = Value::Null;
        } else {
            windows["seven_day"]["resetsAt"] = reset;
        }
        windows["seven_day_opus"] =
            serde_json::json!({"status":"rejected","resetsAt":until,"utilization":1.0});
        sandbox.set_script("acctA", &[event.to_string()]);
        host.send(&user_message("once"));
        let (_, status) = host.finish();
        assert!(status.success());
        let after = sandbox.usage_of("acctA");
        assert_eq!(after.blocked_until, Some(until));
        assert_eq!(after.windows["seven_day"], Window::new(1.0, until));
        assert_observed_window(after.windows["seven_day_opus"], 1.0, until);
        assert_observed_window(after.windows["five_hour"], 0.02, now + 3600);
    }
}

#[test]
fn incomplete_or_contradictory_events_cannot_lift_a_weekly_block() {
    let now = harness_switch::clock::now();
    for (field, value) in [
        ("/isUsingOverage", true.into()),
        ("/isUsingOverage", Value::Null),
        ("/unifiedWindows/seven_day", Value::Null),
        ("/unifiedWindows/seven_day", serde_json::json!({})),
        ("/unifiedWindows/seven_day/status", "rejected".into()),
        ("/unifiedWindows/seven_day/status", Value::Null),
        ("/unifiedWindows/seven_day/utilization", (-0.1).into()),
        ("/unifiedWindows/seven_day/utilization", 1.0.into()),
        ("/unifiedWindows/seven_day/utilization", Value::Null),
        ("/unifiedWindows/seven_day/resetsAt", (now - 1).into()),
        ("/unifiedWindows/seven_day/resetsAt", (now + 60).into()),
        ("/unifiedWindows/seven_day/resetsAt", "unknown".into()),
        ("/unifiedWindows/five_hour/status", "rejected".into()),
        ("/status", Value::Null),
    ] {
        let sandbox = Sandbox::new("uncertain-week");
        sandbox.write_config(&["acctA", "acctB"]);
        let mut command = sandbox.wrapper(&[]);
        command.args(sandbox.stream_args());
        let mut host = Host::start(command);
        host.send(&line_of(INITIALIZE));
        host.read_until_type("control_response");
        let until = now + 86400;
        weekly_block(&sandbox, until, 1.0);
        let mut event = open_week(now);
        *event["rate_limit_info"].pointer_mut(field).expect("field") = value;
        sandbox.set_script("acctA", &[event.to_string()]);
        host.send(&user_message("once"));
        let (_, status) = host.finish();
        assert!(status.success());
        let after = sandbox.usage_of("acctA");
        assert_eq!(after.blocked_until, Some(until), "{event}");
        assert_eq!(
            after.windows["seven_day"],
            Window::new(1.0, until),
            "{event}"
        );
    }
}

#[test]
fn early_recovery_restores_the_preference_without_moving_a_running_chat() {
    let sandbox = Sandbox::new("prefer-recovered");
    sandbox.write_config(&["acctB", "acctA"]);
    let config = std::fs::read_to_string(&sandbox.config).expect("config");
    sandbox.write_raw_config(&format!("{config}strategy = 'fill-first'\n"));
    sandbox.prefer("acctA");
    let now = harness_switch::clock::now();
    weekly_block(&sandbox, now + 86400, 0.0);
    let mut host = start(&sandbox);
    host.read_until_type("result");
    assert_eq!(result_text(&host.seen), "ok from acctB");
    assert!(sandbox.fake_note("acctA.checks").is_empty());

    std::fs::write(sandbox.fake_dir.join("acctA.usage"), check_answer(now)).expect("answer");
    assert!(check_week(&sandbox).status().expect("check").success());
    for (model, expected) in [("sonnet", "acctB"), ("opus", "acctA")] {
        let new = sandbox
            .wrapper(&[])
            .args(["claude", "--model", model, "-p", "new"])
            .output()
            .expect("new session");
        assert!(new.status.success());
        assert!(
            new.stdout
                .starts_with(format!("acct={expected}\n").as_bytes())
        );
    }

    host.send(&user_message("keep going"));
    host.read_until_type("result");
    let (lines, status) = host.finish();
    assert!(status.success());
    assert_eq!(count_type(&lines, "result"), 2);
    assert_eq!(result_text(&lines), "ok from acctB");
    let sessions = Sessions::new(&sandbox.state, "claude");
    assert_eq!(
        sessions.get(SESSION).expect("binding").account.as_str(),
        "acctB"
    );
}

#[test]
fn a_preferred_account_that_hits_a_limit_is_tried_only_once() {
    let sandbox = Sandbox::new("prefer-switch");
    sandbox.write_config(&["acctA", "acctB"]);
    sandbox.prefer("acctB");
    sandbox.set_behavior("acctB", "limited");
    sandbox.set_behavior("acctA", "limited");
    let mut host = start(&sandbox);
    host.read_until_type("result");
    let (lines, _) = host.finish();
    assert_eq!(count_type(&lines, "result"), 1);
    let log = sandbox.decision_log();
    assert!(log.contains("switch from=acctB to=acctA"), "{log}");
    assert_eq!(log.matches(" switch from=").count(), 1, "{log}");
    assert_eq!(log.matches("no-account-left").count(), 1, "{log}");
}
