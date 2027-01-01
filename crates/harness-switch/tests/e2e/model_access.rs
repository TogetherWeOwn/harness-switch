//! Accounts on plans with different models. The first account of each pool has the smaller plan and the better priority.

use std::fs;
use std::process::{Output, Stdio};

use harness_switch::clock;
use harness_switch::sessions::Sessions;
use harness_switch::usage::AccountId;

use crate::sandbox::{Host, Sandbox};

pub const SMALL: &str = "gemini-helium-low\tGemini Helium (Low)\n";
pub const LARGE: &str =
    "gemini-4-neon-low\tGemini Neon (Low)\ngemini-helium-low\tGemini Helium (Low)\n";
pub const CODEX_SMALL: &str = "gpt-6-luna\tGPT-6-Luna\n";
pub const CODEX_LARGE: &str = "gpt-6.3-astra\tGPT-6.3-Astra\ngpt-6-luna\tGPT-6-Luna\n";
pub const CONVERSATION: &str = "5f4f5ae2-9519-40ca-add4-f76886ed463d";

/// Accounts with these models, the earlier ones first in line. One without a list cannot say which it has.
pub fn sandbox(name: &str, cli: &'static str, accounts: &[(&str, Option<&str>)]) -> Sandbox {
    let sandbox = Sandbox::for_cli(name, cli);
    let names: Vec<_> = accounts.iter().map(|(account, _)| *account).collect();
    sandbox.write_config(&names);
    let mut config = fs::read_to_string(&sandbox.config).expect("config");
    for (place, (account, models)) in accounts.iter().enumerate() {
        config.push_str(&format!("[{cli}.accounts.{account}]\npriority = {place}\n"));
        if let Some(models) = models {
            set_models(&sandbox, account, models);
        }
        ask_again(&sandbox, account);
    }
    sandbox.write_raw_config(&config);
    sandbox
}

pub fn set_models(sandbox: &Sandbox, account: &str, models: &str) {
    let file = sandbox.fake_dir.join(format!("{account}.models"));
    fs::write(file, models).expect("models");
}

/// Makes the next start ask the account's CLI for everything it reports, as after another sign-in.
pub fn ask_again(sandbox: &Sandbox, account: &str) {
    let account = AccountId::new(account);
    sandbox.store().expire(&account).expect("expire");
}

pub fn run(sandbox: &Sandbox, args: &[&str]) -> Output {
    sandbox
        .wrapper(&[])
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .args(args)
        .output()
        .expect("run wrapper")
}

/// What a run printed to either stream.
pub fn printed(output: &Output) -> String {
    [&output.stdout, &output.stderr]
        .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
        .concat()
}

fn agy(sandbox: &Sandbox, more: &[&str]) -> String {
    let args = [&["agy", "-p", "hi", "--output-format", "json"], more].concat();
    printed(&run(sandbox, &args))
}

fn codex(sandbox: &Sandbox, more: &[&str]) -> String {
    printed(&run(
        sandbox,
        &[&["codex", "exec", "--json"], more, &["hi"]].concat(),
    ))
}

#[test]
fn a_start_goes_to_the_account_whose_plan_has_its_model() {
    let plans = [("acctA", Some(SMALL)), ("acctB", Some(LARGE))];
    let sandbox = sandbox("models-agy", "antigravity", &plans);
    for (model, account) in [
        ("gemini-4-neon-low", "acctB"),
        ("gemini-4-neon", "acctB"),
        ("Gemini Neon (Low)", "acctB"),
        ("gemini-helium-low", "acctA"),
    ] {
        let answer = agy(&sandbox, &["--model", model]);
        assert!(
            answer.contains(&format!("ok from {account}")),
            "{model}: {answer}"
        );
    }
}

#[test]
fn a_preferred_account_does_not_get_a_start_on_a_model_that_only_another_one_has() {
    let plans = [("acctA", Some(SMALL)), ("acctB", Some(LARGE))];
    let sandbox = sandbox("models-prefer", "antigravity", &plans);
    sandbox.prefer("acctA");
    assert!(agy(&sandbox, &["--model", "gemini-4-neon-low"]).contains("ok from acctB"));
    assert!(agy(&sandbox, &[]).contains("ok from acctA"));
}

#[test]
fn a_codex_start_goes_to_the_account_whose_plan_has_its_model() {
    let plans = [("acctA", Some(CODEX_SMALL)), ("acctB", Some(CODEX_LARGE))];
    let sandbox = sandbox("models-codex", "codex", &plans);
    for (named, account) in [
        (["-m", "gpt-6.3-astra"], "acctB"),
        (["-c", "model=\"gpt-6.3-astra\""], "acctB"),
        (["-m", "gpt-6-luna"], "acctA"),
    ] {
        let answer = codex(&sandbox, &named);
        assert!(
            answer.contains(&format!("ok from {account}")),
            "{named:?}: {answer}"
        );
    }
}

/// `codex app-server` and `agy acp` start before anything names a model.
#[test]
fn a_start_without_a_model_prefers_the_account_that_has_every_model() {
    let plans = [("acctA", Some(CODEX_SMALL)), ("acctB", Some(CODEX_LARGE))];
    let codex_pool = sandbox("models-codex-any", "codex", &plans);
    let lines = crate::codex::run_app_server(&codex_pool, &[]);
    assert!(lines.join("\n").contains("ok from acctB"), "{lines:#?}");

    let plans = [("acctA", Some(SMALL)), ("acctB", Some(LARGE))];
    let agy_pool = sandbox("models-agy-any", "antigravity", &plans);
    assert!(agy(&agy_pool, &[]).contains("ok from acctB"));
    agy_pool.set_behavior("acctB", "spent");
    ask_again(&agy_pool, "acctB");
    assert!(agy(&agy_pool, &[]).contains("ok from acctA"));
}

#[test]
fn an_account_that_has_not_listed_its_models_comes_after_one_known_to_have_the_model() {
    let neon = ["--model", "gemini-4-neon-low"];
    let plans = [
        ("acctA", Some(SMALL)),
        ("acctB", None),
        ("acctC", Some(LARGE)),
    ];
    let sandbox = sandbox("models-unknown", "antigravity", &plans);
    assert!(agy(&sandbox, &neon).contains("ok from acctC"));
    sandbox.set_behavior("acctC", "spent");
    ask_again(&sandbox, "acctC");
    assert!(agy(&sandbox, &neon).contains("ok from acctB"));
}

/// Without a network Codex still lists models, but not from what the plan has.
#[test]
fn a_list_from_codex_without_a_network_does_not_count() {
    let plans = [("acctA", Some(CODEX_LARGE)), ("acctB", Some(CODEX_LARGE))];
    let sandbox = sandbox("models-codex-offline", "codex", &plans);
    sandbox.set_behavior("acctA", "offline");
    run(&sandbox, &["status", "codex"]);
    sandbox.set_behavior("acctA", "ok");
    assert!(codex(&sandbox, &["-m", "gpt-6.3-astra"]).contains("ok from acctB"));
}

#[test]
fn when_no_account_has_the_model_the_clis_own_message_reaches_the_caller() {
    let plans = [("acctA", Some(SMALL)), ("acctB", Some(SMALL))];
    let agy_pool = sandbox("models-agy-none", "antigravity", &plans);
    let refused = agy(&agy_pool, &["--model", "gemini-4-neon-low"]);
    assert!(
        refused.contains("model gemini-4-neon-low is not recognized as a known model"),
        "{refused}"
    );

    // One account has it, but it is out of the pool.
    let plans = [("acctA", Some(CODEX_SMALL)), ("acctB", Some(CODEX_LARGE))];
    let codex_pool = sandbox("models-codex-none", "codex", &plans);
    run(&codex_pool, &["account", "disable", "codex", "acctB"]);
    let refused = codex(&codex_pool, &["-m", "gpt-6.3-astra"]);
    assert!(
        refused.contains("The 'gpt-6.3-astra' model is not supported"),
        "{refused}"
    );
}

/// The account that has the model is out for now. Its CLI says so, which tells more than that another plan lacks the model.
#[test]
fn a_start_waits_for_the_account_that_has_its_model_rather_than_fail_on_another() {
    let plans = [("acctA", Some(SMALL)), ("acctB", Some(LARGE))];
    let sandbox = sandbox("models-out", "antigravity", &plans);
    sandbox.set_behavior("acctB", "limited");
    let neon = ["--model", "gemini-4-neon-low"];
    for _ in 0..2 {
        let answer = agy(&sandbox, &neon);
        assert!(answer.contains("exhausted your quota"), "{answer}");
    }
}

#[test]
fn a_resumed_chat_leaves_an_account_whose_plan_lacks_its_model() {
    let plans = [("acctA", Some(SMALL)), ("acctB", Some(LARGE))];
    let sandbox = sandbox("models-resume", "antigravity", &plans);
    let resume = |model| {
        agy(
            &sandbox,
            &["--conversation", CONVERSATION, "--model", model],
        )
    };
    assert!(resume("gemini-helium-low").contains("ok from acctA"));
    assert!(resume("gemini-4-neon-low").contains("ok from acctB"));
    assert!(resume("gemini-helium-low").contains("ok from acctB"));
}

/// The chat last ran on `acctA`, five hours ago.
pub fn lives_on_a(sandbox: &Sandbox) {
    let sessions = Sessions::new(&sandbox.state, sandbox.cli);
    sessions
        .bind(
            CONVERSATION,
            &AccountId::new("acctA"),
            clock::now() - 5 * 3_600,
        )
        .expect("bind");
}

/// A list can fail, and one from Codex with an API key never counts. That is no proof that the account lacks the model.
#[test]
fn a_resumed_chat_stays_on_an_account_that_has_not_listed_its_models() {
    let agy_pool = sandbox(
        "models-stay-agy",
        "antigravity",
        &[("acctA", None), ("acctB", Some(LARGE))],
    );
    let codex_pool = sandbox(
        "models-stay-codex",
        "codex",
        &[("acctA", None), ("acctB", Some(CODEX_LARGE))],
    );
    let resume_agy = [
        "--conversation",
        CONVERSATION,
        "--model",
        "gemini-4-neon-low",
    ];
    let resume_codex = ["-m", "gpt-6.3-astra", "resume", CONVERSATION];
    lives_on_a(&agy_pool);
    lives_on_a(&codex_pool);
    for _ in 0..2 {
        let answer = agy(&agy_pool, &resume_agy);
        assert!(answer.contains("ok from acctA"), "{answer}");
        let answer = codex(&codex_pool, &resume_codex);
        assert!(answer.contains("ok from acctA"), "{answer}");
    }
}

#[test]
fn a_chat_that_only_sees_the_limit_of_the_account_with_its_model_keeps_its_home() {
    let plans = [("acctA", Some(SMALL)), ("acctB", Some(LARGE))];
    let sandbox = sandbox("models-limit-home", "antigravity", &plans);
    lives_on_a(&sandbox);
    sandbox.set_behavior("acctB", "limited");
    let resume = |model| {
        agy(
            &sandbox,
            &["--conversation", CONVERSATION, "--model", model],
        )
    };
    let answer = resume("gemini-4-neon-low");
    assert!(answer.contains("exhausted your quota"), "{answer}");
    let answer = resume("gemini-helium-low");
    assert!(answer.contains("ok from acctA"), "{answer}");
}

pub fn acp(sandbox: &Sandbox) -> Host {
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

/// The lines up to the answer.
pub fn request(host: &mut Host, id: u32, method: &str, params: &str) -> String {
    let before = host.seen.len();
    host.send(&format!(
        r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{{"sessionId":"{CONVERSATION}",{params}}}}}"#
    ));
    host.read_until("the answer", |line| line.contains(&format!(r#""id":{id}"#)));
    host.seen[before..].join("\n")
}

fn choose(host: &mut Host, id: u32, model: &str) -> String {
    let option = format!(r#""configId":"model","value":"{model}""#);
    request(host, id, "session/set_config_option", &option)
}

fn prompt(host: &mut Host, id: u32) -> String {
    request(host, id, "session/prompt", r#""prompt":[]"#)
}

/// The account that has every model is out when the session starts, so it starts on another one.
#[test]
fn an_acp_session_moves_when_its_account_refuses_the_model_its_host_chose() {
    let plans = [
        ("acctA", Some(SMALL)),
        ("acctB", Some(LARGE)),
        ("acctC", None),
    ];
    let sandbox = sandbox("models-acp", "antigravity", &plans);
    sandbox.set_behavior("acctB", "spent");
    sandbox.set_behavior("acctC", "signed-out");
    let mut host = acp(&sandbox);
    assert!(prompt(&mut host, 2).contains("ok from acctA"));
    sandbox.set_behavior("acctB", "ok");
    let recorded = sandbox.store().file(&AccountId::new("acctB"));
    fs::remove_file(recorded).expect("forget the limit");
    run(&sandbox, &["status", "antigravity"]);

    let chosen = choose(&mut host, 3, "gemini-4-neon");
    assert!(chosen.contains("result"), "{chosen}");
    assert!(prompt(&mut host, 4).contains("ok from acctB"));

    let unknown = choose(&mut host, 5, "gemini-5");
    assert!(unknown.contains("Unknown model ID: gemini-5"), "{unknown}");
    assert!(prompt(&mut host, 6).contains("ok from acctB"));
    assert_eq!(host.finish().1.code(), Some(0));
}

#[test]
fn after_a_limit_a_session_moves_only_to_an_account_that_has_its_model() {
    for (third, answer) in [(LARGE, "ok from acctC"), (SMALL, "exhausted your quota")] {
        let plans = [
            ("acctA", Some(LARGE)),
            ("acctB", Some(SMALL)),
            ("acctC", Some(third)),
        ];
        let sandbox = sandbox("models-acp-limit", "antigravity", &plans);
        sandbox.set_behavior("acctA", "limited");
        let mut host = acp(&sandbox);
        choose(&mut host, 2, "gemini-4-neon");
        assert!(prompt(&mut host, 3).contains("exhausted your quota"));
        let next = prompt(&mut host, 4);
        assert!(next.contains(answer), "{next}");
        host.finish();
    }
}

#[test]
fn status_says_why_a_start_passes_an_account_over() {
    let plans = [
        ("acctA", Some(SMALL)),
        ("acctB", Some(LARGE)),
        ("acctC", None),
    ];
    let sandbox = sandbox("models-status", "antigravity", &plans);
    let table = printed(&run(&sandbox, &["status", "antigravity"]));
    let line = |account: &str| {
        let start = format!("{account}: ");
        let mut lines = table.lines().filter(|line| line.starts_with(&start));
        lines.next().map(str::to_owned)
    };
    let lacks = line("acctA").expect("a reason");
    assert!(lacks.contains("lacks 1 model"), "{lacks}");
    assert!(lacks.ends_with("gemini-4-neon-low"), "{lacks}");
    assert_eq!(line("acctB"), None);
    let unknown = line("acctC").expect("a reason");
    assert!(unknown.contains("has not listed its models"), "{unknown}");

    let json = run(&sandbox, &["status", "antigravity", "--json"]);
    let json: serde_json::Value = serde_json::from_slice(&json.stdout).expect("json");
    let accounts = &json["clis"][0]["accounts"];
    let missing = [0, 1, 2].map(|at| accounts[at]["missing_models"].clone());
    let expected = [
        serde_json::json!(["gemini-4-neon-low"]),
        serde_json::json!([]),
        serde_json::Value::Null,
    ];
    assert_eq!(missing, expected);
}

/// `missing_models` of each account in `status --json`.
fn missing_models(sandbox: &Sandbox) -> Vec<serde_json::Value> {
    let json = run(sandbox, &["status", "antigravity", "--json"]);
    let json: serde_json::Value = serde_json::from_slice(&json.stdout).expect("json");
    let accounts = json["clis"][0]["accounts"].as_array().expect("accounts");
    let missing = accounts.iter().map(|it| it["missing_models"].clone());
    missing.collect()
}

/// Whoever reads the status would else take a model that only `acctB` has for one that `acctA` can run.
#[test]
fn status_names_the_models_of_an_account_that_is_out_of_rotation() {
    let expected = [
        serde_json::json!(["gemini-4-neon-low"]),
        serde_json::json!([]),
        serde_json::Value::Null,
    ];
    for out in [
        "disabled",
        "signed out",
        "cordon = true",
        "ends_at = 2020-01-01",
    ] {
        let plans = [
            ("acctA", Some(SMALL)),
            ("acctB", Some(LARGE)),
            ("acctC", None),
        ];
        let sandbox = sandbox("models-status-out", "antigravity", &plans);
        assert_eq!(missing_models(&sandbox), expected, "before {out}");
        match out {
            "disabled" => {
                run(&sandbox, &["account", "disable", "antigravity", "acctB"]);
            }
            "signed out" => {
                sandbox.set_behavior("acctB", "signed-out");
                ask_again(&sandbox, "acctB");
                run(&sandbox, &["status", "antigravity"]);
            }
            option => {
                let config = fs::read_to_string(&sandbox.config).expect("config");
                let account = "[antigravity.accounts.acctB]\n";
                sandbox.write_raw_config(&config.replace(account, &format!("{account}{option}\n")));
            }
        }
        assert_eq!(missing_models(&sandbox), expected, "{out}");
    }
}

/// `acctC` can take Hydrogen, but nobody in rotation can take Neon, so a start on Neon still goes to `acctA`. The table may not
/// say that it goes elsewhere.
#[test]
fn the_table_names_missing_models_without_saying_where_a_start_goes() {
    let hydrogen =
        "gemini-4-hydrogen-low\tGemini Hydrogen (Low)\ngemini-helium-low\tGemini Helium (Low)\n";
    let plans = [
        ("acctA", Some(SMALL)),
        ("acctB", Some(LARGE)),
        ("acctC", Some(hydrogen)),
    ];
    let sandbox = sandbox("models-status-mixed", "antigravity", &plans);
    run(&sandbox, &["status", "antigravity"]); // reads the lists
    run(&sandbox, &["account", "disable", "antigravity", "acctB"]);
    run(&sandbox, &["account", "prefer", "antigravity", "acctA"]);
    let table = printed(&run(&sandbox, &["status", "antigravity"]));
    let line = table.lines().find(|line| line.starts_with("acctA: "));
    assert_eq!(
        line,
        Some(
            "acctA: its plan lacks 2 models that another account has: gemini-4-hydrogen-low, gemini-4-neon-low"
        )
    );
    assert!(agy(&sandbox, &["--model", "gemini-4-hydrogen-low"]).contains("ok from acctC"));
    let neon = agy(&sandbox, &["--model", "gemini-4-neon-low"]);
    // Its CLI refuses the name and says what `acctA` has.
    assert!(
        neon.contains("Gemini Helium") && !neon.contains("Hydrogen"),
        "{neon}"
    );
}

/// What a start can't get anyway does not put an account behind others.
#[test]
fn a_start_without_a_model_ignores_the_models_of_an_account_that_is_out_of_rotation() {
    let plans = [
        ("acctA", Some(SMALL)),
        ("acctB", Some(LARGE)),
        ("acctC", None),
    ];
    let sandbox = sandbox("models-any-out", "antigravity", &plans);
    run(&sandbox, &["account", "disable", "antigravity", "acctB"]);
    assert!(agy(&sandbox, &[]).contains("ok from acctA"));
}

#[test]
fn a_list_counts_until_it_is_due_or_the_account_signs_in_again() {
    let plans = [("acctA", Some(SMALL)), ("acctB", Some(LARGE))];
    let sandbox = sandbox("models-again", "antigravity", &plans);
    let neon = ["--model", "gemini-4-neon-low"];
    assert!(agy(&sandbox, &neon).contains("ok from acctB"));
    set_models(&sandbox, "acctA", LARGE);
    assert!(agy(&sandbox, &neon).contains("ok from acctB"));
    assert_eq!(sandbox.fake_note("acctA.lists"), "models\n");

    let now = harness_switch::clock::now();
    let account = AccountId::new("acctA");
    sandbox.store().sign_in(&account, now).expect("sign in");
    assert!(agy(&sandbox, &neon).contains("ok from acctA"));
}
