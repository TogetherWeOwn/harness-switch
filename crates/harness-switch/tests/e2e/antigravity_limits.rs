//! Antigravity's four limits: a week and five hours for the Gemini models, and the same again for the Claude and GPT ones.

use std::fs;
use std::process::Stdio;

use crate::sandbox::{Host, Sandbox};

const CLAUDE: &str = "claude-opus-5-5-low";
const GEMINI: &str = "gemini-4-neon-low";
const CONVERSATION: &str = "5f4f5ae2-9519-40ca-add4-f76886ed463d";
const HOUR: &str = "2100-01-01T00:00:00Z";
const WEEK: &str = "2100-01-08T00:00:00Z";
const SOONER_WEEK: &str = "2100-01-07T00:00:00Z";

/// The id of a limit, what is left of it and when it resets.
type Bucket<'a> = (&'a str, f64, Option<&'a str>);

/// What `agy usage --json` prints for an account with these limits. One that nothing has used yet has no reset time.
fn usage_line(buckets: &[Bucket]) -> String {
    let buckets: Vec<_> = buckets
        .iter()
        .map(|(id, left, reset)| {
            let window = if id.ends_with("5h") { "5h" } else { "weekly" };
            let reset = reset.map_or_else(String::new, |at| format!(r#","reset_time":"{at}""#));
            format!(r#"{{"id":"{id}","window":"{window}","remaining_fraction":{left}{reset}}}"#)
        })
        .collect();
    format!(
        r#"{{"status":"SUCCESS","command":{{"name":"usage","data":{{"groups":[{{"buckets":[{}]}}]}}}}}}"#,
        buckets.join(",")
    )
}

fn sandbox(name: &str, accounts: &[(&str, &[Bucket])]) -> Sandbox {
    let sandbox = Sandbox::for_cli(name, "antigravity");
    let names: Vec<_> = accounts.iter().map(|(account, _)| *account).collect();
    sandbox.write_config(&names);
    for (account, buckets) in accounts {
        set_usage(&sandbox, account, buckets);
    }
    sandbox
}

fn set_usage(sandbox: &Sandbox, account: &str, buckets: &[Bucket]) {
    let file = sandbox.fake_dir.join(format!("{account}.usage"));
    fs::write(file, usage_line(buckets)).expect("usage");
}

fn limits([gemini_week, gemini_hours, other_week, other_hours]: [f64; 4]) -> [Bucket<'static>; 4] {
    [
        ("gemini-weekly", gemini_week, Some(WEEK)),
        ("gemini-5h", gemini_hours, Some(HOUR)),
        ("3p-weekly", other_week, Some(WEEK)),
        ("3p-5h", other_hours, Some(HOUR)),
    ]
}

fn run(sandbox: &Sandbox, args: &[&str]) -> String {
    let output = sandbox
        .wrapper(&[])
        .stdin(Stdio::null())
        .args(args)
        .output()
        .expect("run wrapper");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// What a print run on `model` answers.
fn ask(sandbox: &Sandbox, model: Option<&str>, more: &[&str]) -> String {
    let mut args = vec!["agy", "-p", "hi", "--output-format", "json"];
    args.extend(model.iter().flat_map(|model| ["--model", model]));
    args.extend(more);
    run(sandbox, &args)
}

#[test]
fn a_start_goes_by_the_limits_of_its_model_only() {
    // The Gemini week of the first account is spent, and so are the Claude and GPT hours of the second.
    let sandbox = sandbox(
        "agy-limits-pick",
        &[
            ("acctA", &limits([0.0, 0.5, 0.6, 0.6])),
            ("acctB", &limits([0.6, 0.6, 0.5, 0.0])),
        ],
    );
    for (model, account) in [
        (Some(CLAUDE), "acctA"),
        (Some("gpt-oss-120b"), "acctA"),
        (Some(GEMINI), "acctB"),
        (None, "acctB"),
    ] {
        let answer = ask(&sandbox, model, &[]);
        let ran = format!("ok from {account}");
        assert!(answer.contains(&ran), "{model:?}: {answer}");
    }
}

#[test]
fn a_chat_stays_on_its_account_while_the_limits_of_its_model_have_room() {
    let plenty = limits([0.9; 4]);
    let sandbox = sandbox("agy-limits-stay", &[("acctA", &plenty), ("acctB", &plenty)]);
    let resumed = ["--conversation", CONVERSATION];
    assert!(ask(&sandbox, Some(CLAUDE), &resumed).contains("ok from acctA"));

    set_usage(&sandbox, "acctA", &limits([0.0, 0.0, 0.5, 0.5]));
    let sandbox = with_new_readings(sandbox);
    assert!(ask(&sandbox, Some(CLAUDE), &resumed).contains("ok from acctA"));

    set_usage(&sandbox, "acctA", &limits([0.5, 0.5, 0.0, 0.5]));
    let sandbox = with_new_readings(sandbox);
    assert!(ask(&sandbox, Some(CLAUDE), &resumed).contains("ok from acctB"));
}

/// The next start asks every account for its usage again.
fn with_new_readings(sandbox: Sandbox) -> Sandbox {
    for account in ["acctA", "acctB"] {
        let account = harness_switch::usage::AccountId::new(account);
        sandbox.store().expire(&account).expect("expire");
    }
    sandbox
}

#[test]
fn a_quota_message_blocks_only_the_limits_of_the_model_that_ran() {
    for (limited, other) in [(CLAUDE, GEMINI), (GEMINI, CLAUDE)] {
        let plenty = limits([0.9; 4]);
        let sandbox = sandbox(
            "agy-limits-block",
            &[("acctA", &plenty), ("acctB", &plenty)],
        );
        sandbox.set_behavior("acctA", "limited");
        assert!(ask(&sandbox, Some(limited), &[]).contains("exhausted your quota"));
        sandbox.set_behavior("acctA", "ok");

        assert!(ask(&sandbox, Some(other), &[]).contains("ok from acctA"));
        assert!(ask(&sandbox, Some(limited), &[]).contains("ok from acctB"));
    }
}

fn acp(sandbox: &Sandbox) -> Host {
    let mut command = sandbox.wrapper(&[]);
    command.args(["agy", "acp"]);
    let mut host = Host::start(command);
    host.send(r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":1}}"#);
    host.send(
        r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":"/w","mcpServers":[]}}"#,
    );
    host.read_until("the session", |line| line.contains(r#""id":1"#));
    host
}

fn request(host: &mut Host, id: u32, method: &str, params: &str) {
    host.send(&format!(
        r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{{"sessionId":"{CONVERSATION}",{params}}}}}"#
    ));
    host.read_until("the answer", |line| line.contains(&format!(r#""id":{id}"#)));
}

fn choose(host: &mut Host, id: u32, model: &str) {
    let option = format!(r#""configId":"model","value":"{model}""#);
    request(host, id, "session/set_config_option", &option);
}

fn prompt(host: &mut Host, id: u32) -> String {
    let before = host.seen.len();
    request(host, id, "session/prompt", r#""prompt":[]"#);
    host.seen[before..].join("\n")
}

#[test]
fn an_individual_quota_warning_blocks_only_its_model_family_until_the_reported_reset() {
    let seconds = 162 * 3600 + 18 * 60 + 42;
    for (use_acp, model) in [
        (false, CLAUDE),
        (false, GEMINI),
        (true, CLAUDE),
        (true, GEMINI),
    ] {
        let plenty = limits([0.9; 4]);
        let sandbox = sandbox(
            "agy-individual-quota",
            &[("acctA", &plenty), ("acctB", &plenty)],
        );
        sandbox.set_behavior("acctA", "individual-quota");
        let before = harness_switch::clock::now();
        if use_acp {
            let mut host = acp(&sandbox);
            choose(&mut host, 2, model);
            assert!(prompt(&mut host, 3).contains("Individual quota reached"));
            host.finish();
        } else {
            assert!(ask(&sandbox, Some(model), &[]).contains("Individual quota reached"));
        }
        let usage = sandbox.usage_of("acctA");
        let (blocked, other) = if model == CLAUDE {
            (usage.blocked_until_3p, usage.blocked_until)
        } else {
            (usage.blocked_until, usage.blocked_until_3p)
        };
        assert_eq!(other, None, "{model}, ACP={use_acp}");
        let after = harness_switch::clock::now();
        assert!(
            blocked.is_some_and(|until| (before + seconds..=after + seconds).contains(&until)),
            "{model}, ACP={use_acp}: {blocked:?}"
        );
    }
}

#[test]
fn an_acp_session_moves_by_the_limits_of_the_model_its_host_chose() {
    let sandbox = sandbox(
        "agy-limits-acp-move",
        &[
            ("acctA", &limits([0.9; 4])),
            ("acctB", &limits([0.9, 0.9, 0.0, 0.9])),
            ("acctC", &limits([0.0, 0.9, 0.9, 0.9])),
        ],
    );
    sandbox.set_behavior("acctA", "limited");
    let mut host = acp(&sandbox);
    choose(&mut host, 2, "claude-opus-5-5");
    assert!(prompt(&mut host, 3).contains("exhausted your quota"));
    assert!(prompt(&mut host, 4).contains("ok from acctC"));
    host.finish();

    sandbox.set_behavior("acctA", "ok");
    assert!(ask(&sandbox, Some(GEMINI), &[]).contains("ok from acctA"));
}

/// `agy` works on several requests at once, and refuses one about a session that it is still opening.
#[test]
fn a_moved_acp_session_is_open_before_it_gets_the_model_its_host_chose() {
    let plenty = limits([0.9; 4]);
    let sandbox = sandbox("agy-acp-order", &[("acctA", &plenty), ("acctB", &plenty)]);
    sandbox.set_behavior("acctA", "limited");
    sandbox.set_behavior("acctB", "at-once");
    let mut host = acp(&sandbox);
    choose(&mut host, 2, "gemini-4-neon");
    assert!(prompt(&mut host, 3).contains("exhausted your quota"));
    assert!(prompt(&mut host, 4).contains("ok from acctB"));
    assert_eq!(host.finish().1.code(), Some(0));
}

/// `agy acp` starts before its host names a model, so it starts by the Gemini limits.
#[test]
fn an_acp_session_leaves_an_account_that_has_no_room_for_the_model_before_its_prompt() {
    let spent = limits([0.9, 0.9, 0.0, 0.9]);
    let sandbox = sandbox(
        "agy-limits-acp-choice",
        &[("acctA", &spent), ("acctB", &limits([0.8; 4]))],
    );
    let mut host = acp(&sandbox);
    choose(&mut host, 2, "gemini-4-neon");
    assert!(prompt(&mut host, 3).contains("ok from acctA"));
    choose(&mut host, 4, "claude-opus-5-5");
    assert!(prompt(&mut host, 5).contains("ok from acctB"));
    let (lines, status) = host.finish();
    assert_eq!(status.code(), Some(0));
    assert!(
        !lines.iter().any(|line| line.contains("error")),
        "{lines:#?}"
    );

    let methods: Vec<_> = sandbox
        .fake_note("acctB.stdin")
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("json"))
        .map(|line| line["method"].as_str().unwrap_or_default().to_owned())
        .collect();
    let setup = ["initialize", "session/resume", "session/set_config_option"];
    assert_eq!(methods, [&setup[..], &["session/prompt"]].concat());
    let prompts = sandbox.fake_note("acctA.stdin");
    assert_eq!(prompts.matches("session/prompt").count(), 1);
}

#[test]
fn an_acp_session_stays_when_no_account_has_room_for_the_model() {
    let spent = limits([0.9, 0.9, 0.0, 0.9]);
    let sandbox = sandbox(
        "agy-limits-acp-none",
        &[("acctA", &spent), ("acctB", &spent)],
    );
    let mut host = acp(&sandbox);
    choose(&mut host, 2, "claude-opus-5-5");
    assert!(prompt(&mut host, 3).contains("ok from acctA"));
    assert_eq!(host.finish().1.code(), Some(0));
    assert!(sandbox.fake_note("acctB.stdin").is_empty());
}

/// The answer has only the limits of the account it comes from, and the account that ranks first has only one. It counts as
/// unused in the Gemini hours, and not at all in the limits of the models its plan lacks.
#[test]
fn agy_usage_shows_the_pool_in_every_limit_over_the_accounts_that_have_its_models() {
    let sandbox = sandbox(
        "agy-limits-pool",
        &[
            ("acctA", &[("gemini-weekly", 0.88, Some(SOONER_WEEK))]),
            (
                "acctB",
                &[
                    ("gemini-weekly", 0.72, Some(WEEK)),
                    ("gemini-5h", 1.0, None),
                    ("3p-weekly", 1.0, None),
                    ("3p-5h", 1.0, None),
                ],
            ),
            (
                "acctC",
                &[
                    ("gemini-weekly", 0.5, Some(WEEK)),
                    ("gemini-5h", 0.5, Some(HOUR)),
                    ("3p-weekly", 0.4, Some(WEEK)),
                    ("3p-5h", 1.0, None),
                ],
            ),
        ],
    );
    let expected = usage_line(&[
        ("gemini-weekly", 0.7, Some(SOONER_WEEK)),
        ("gemini-5h", 0.8333, Some(HOUR)),
        ("3p-weekly", 0.7, Some(WEEK)),
        ("3p-5h", 1.0, None),
    ]);
    assert_eq!(run(&sandbox, &["agy", "usage", "--json"]).trim(), expected);
}

#[test]
fn agy_usage_shows_every_limit_when_the_account_that_has_them_is_out() {
    let sandbox = sandbox(
        "agy-limits-pool-out",
        &[
            ("acctA", &[("gemini-weekly", 0.5, Some(WEEK))]),
            ("acctB", &limits([0.0, 0.5, 0.4, 0.3])),
        ],
    );
    // Its week is full, so it cannot use what is left of its 5 hours. acctA has room and no 5 hours.
    let expected = usage_line(&[
        ("gemini-weekly", 0.25, Some(WEEK)),
        ("gemini-5h", 0.5, Some(WEEK)),
        ("3p-weekly", 0.4, Some(WEEK)),
        ("3p-5h", 0.3, Some(HOUR)),
    ]);
    assert_eq!(run(&sandbox, &["agy", "usage", "--json"]).trim(), expected);
}

/// The windows of the account `status --json` lists first, each with its use and its reset.
fn status_windows(sandbox: &Sandbox) -> Vec<(String, f64, Option<String>)> {
    let status = run(sandbox, &["status", "antigravity", "--json"]);
    let status: serde_json::Value = serde_json::from_str(&status).expect("status");
    let windows = status["clis"][0]["accounts"][0]["windows"].as_array();
    windows
        .expect("windows")
        .iter()
        .map(|window| {
            assert_eq!(window["rolled_over"], false, "{window}");
            (
                window["name"].as_str().expect("name").to_owned(),
                window["used_percent"].as_f64().expect("percent"),
                window["resets_at"].as_str().map(str::to_owned),
            )
        })
        .collect()
}

#[test]
fn status_shows_every_limit_the_account_has_now() {
    let sandbox = sandbox(
        "agy-limits-status",
        &[
            (
                "acctA",
                &[
                    ("gemini-weekly", 0.72, Some(WEEK)),
                    ("gemini-5h", 0.9, Some(HOUR)),
                    ("3p-weekly", 0.4, Some(WEEK)),
                    ("3p-5h", 1.0, None),
                ],
            ),
            ("acctB", &limits([0.5; 4])),
        ],
    );
    let shown =
        |name: &str, used, reset: Option<&str>| (name.to_owned(), used, reset.map(str::to_owned));
    assert_eq!(
        status_windows(&sandbox),
        [
            shown("five_hour", 10.0, Some(HOUR)),
            shown("five_hour_3p", 0.0, None),
            shown("seven_day", 28.0, Some(WEEK)),
            shown("seven_day_3p", 60.0, Some(WEEK)),
        ]
    );
    let table = run(&sandbox, &["status", "antigravity"]);
    assert!(table.contains("five_hour_3p 0% (unused)"), "{table}");
    assert!(table.contains("seven_day_3p 60% resets"), "{table}");
    for total in [
        "5 hours: 140% left of 200%, 2 accounts\n",
        "week: 122% left of 200%, 2 accounts\n",
        "5 hours (3p): 150% left of 200%, 2 accounts\n",
        "week (3p): 90% left of 200%, 2 accounts\n",
    ] {
        assert!(table.contains(total), "{table}");
    }

    // A smaller plan has the weekly Gemini limit alone.
    set_usage(&sandbox, "acctA", &[("gemini-weekly", 0.96, Some(WEEK))]);
    let sandbox = with_new_readings(sandbox);
    assert_eq!(
        status_windows(&sandbox),
        [shown("seven_day", 4.0, Some(WEEK))]
    );
}

#[test]
fn status_says_until_when_a_quota_message_holds_back_the_claude_and_gpt_models() {
    let sandbox = sandbox("agy-limits-status-block", &[("acctA", &limits([0.9; 4]))]);
    sandbox.set_behavior("acctA", "limited");
    ask(&sandbox, Some(CLAUDE), &[]);
    let status = run(&sandbox, &["status", "antigravity", "--json"]);
    let status: serde_json::Value = serde_json::from_str(&status).expect("status");
    let account = &status["clis"][0]["accounts"][0];
    assert_eq!(account["blocked_until"], serde_json::Value::Null);
    assert_eq!(account["rank"], 1);
    let until = account["blocked_until_3p"].as_str().expect("a time");
    let table = run(&sandbox, &["status", "antigravity"]);
    assert!(table.contains(&format!("{until} (3p)")), "{table}");
}
