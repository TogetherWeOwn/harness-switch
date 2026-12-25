//! `agy acp` ends a prompt that failed like one it answered. Only its text tells them apart. Seen in 1.6.4, once its quota was
//! used up:
//!
//! ```text
//! {"jsonrpc":"2.0","method":"session/update", ... "agent_message_chunk","content":{"type":"text","text":"\n⚠ You have exhausted your quota on this model.\n"} ...}
//! {"jsonrpc":"2.0","result":{"stopReason":"end_turn"},"id":4}
//! ```

use std::process::Stdio;

use harness_switch::sessions::Sessions;
use harness_switch::usage::AccountId;

use crate::sandbox::{Host, Sandbox};

const CHAT: &str = "5f4f5ae2-9519-40ca-add4-f76886ed463d";
const QUOTA: &str = "\n⚠ You have exhausted your quota on this model.\n";
const SIGN_IN: &str = "\n⚠ Your sign-in is no longer valid.\n";
const MODEL: &str = "\n⚠ The model was not found.\n";
const CANCEL: &str = r#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"5f4f5ae2-9519-40ca-add4-f76886ed463d"}}"#;

fn update(kind: &str, rest: &serde_json::Value) -> String {
    let mut update = serde_json::json!({"sessionUpdate": kind});
    let members = rest.as_object().expect("members").clone();
    update.as_object_mut().expect("an object").extend(members);
    let params = serde_json::json!({"sessionId": CHAT, "update": update});
    serde_json::json!({"jsonrpc": "2.0", "method": "session/update", "params": params}).to_string()
}

fn says(text: &str) -> String {
    let content = serde_json::json!({"content": {"type": "text", "text": text}});
    update("agent_message_chunk", &content)
}

fn stops(reason: &str) -> String {
    format!(r#"{{"jsonrpc":"2.0","result":{{"stopReason":"{reason}"}},"id":$ID}}"#)
}

/// The turn in which `agy` says each of these and then ends it as an answered one.
fn ended(said: &[&str]) -> Vec<String> {
    let said = said.iter().map(|text| says(text));
    said.chain([stops("end_turn")]).collect()
}

fn sandbox(name: &str, accounts: &[&str]) -> Sandbox {
    let sandbox = Sandbox::for_cli(name, "antigravity");
    sandbox.write_config(accounts);
    sandbox
}

/// The chat lives on `acctA`, which is full for now. Any other account shows its history when it loads the chat.
fn full_at_home(name: &str, accounts: &[&str]) -> Sandbox {
    let sandbox = sandbox(name, accounts);
    assert!(resume(&sandbox).contains("ok from acctA"));
    assert_eq!(home(&sandbox).as_deref(), Some("acctA"));
    let far = harness_switch::clock::now() + 3_600;
    sandbox.seed("acctA", &[], Some(far));
    for account in &accounts[1..] {
        let history = sandbox.fake_dir.join(format!("{account}.history"));
        std::fs::write(history, says("ok from acctA")).expect("history");
    }
    sandbox
}

fn turns(sandbox: &Sandbox, account: &str, script: &[String]) {
    sandbox.set_behavior(account, "turns");
    sandbox.set_script(account, script);
}

fn has_room(sandbox: &Sandbox, account: &str) {
    sandbox.seed(account, &[], Some(1));
}

fn blocked(sandbox: &Sandbox, account: &str) -> bool {
    let until = sandbox.usage_of(account).blocked_until;
    until.is_some_and(|until| until > harness_switch::clock::now())
}

fn home(sandbox: &Sandbox) -> Option<String> {
    let binding = Sessions::new(&sandbox.state, "antigravity").get(CHAT);
    binding.map(|binding| binding.account.to_string())
}

/// What the chat's next turn answers in a new process.
fn resume(sandbox: &Sandbox) -> String {
    let args = ["agy", "-p", "hi", "--output-format", "json"];
    let mut command = sandbox.wrapper(&[]);
    command.args(args).args(["--conversation", CHAT]);
    let output = command.stdin(Stdio::null()).output().expect("run wrapper");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn request(id: u32, method: &str) -> String {
    format!(
        r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{{"sessionId":"{CHAT}","cwd":"/w","mcpServers":[],"modelId":"m","prompt":[]}}}}"#
    )
}

fn id_of(line: &str) -> serde_json::Value {
    serde_json::from_str::<serde_json::Value>(line).unwrap_or_default()["id"].clone()
}

/// `agy acp` with the request `id` of this method answered, which opens or prompts the chat.
fn ask(host: &mut Host, id: u32, method: &str) {
    host.send(&request(id, method));
    host.read_until("the answer", |line| id_of(line) == id);
}

fn acp(sandbox: &Sandbox, opens: &str) -> Host {
    let mut command = sandbox.wrapper(&[]);
    command.args(["agy", "acp"]);
    let mut host = Host::start(command);
    ask(&mut host, 1, opens);
    host
}

fn prompts(sandbox: &Sandbox, account: &str) -> usize {
    let got = sandbox.fake_note(&format!("{account}.stdin"));
    got.matches("session/prompt").count()
}

/// Loads the chat on `acctB`, which answers one prompt with `turn`. Returns what the host saw of it.
fn one_turn_on_b(sandbox: &Sandbox, turn: &[String]) -> Vec<String> {
    turns(sandbox, "acctB", turn);
    let mut host = acp(sandbox, "session/load");
    ask(&mut host, 2, "session/prompt");
    let (lines, status) = host.finish();
    assert_eq!(status.code(), Some(0), "{lines:#?}");
    sandbox.set_behavior("acctB", "ok");
    assert_eq!(prompts(sandbox, "acctA"), 0);
    assert_eq!(prompts(sandbox, "acctB"), 1);
    let loaded = lines.iter().position(|line| id_of(line) == 1);
    lines[loaded.expect("the load's answer") + 1..].to_vec()
}

#[test]
fn a_chat_stays_on_its_account_when_its_prompt_failed_on_another_one() {
    for (case, error, limit) in [
        ("quota", QUOTA, true),
        ("sign-in", SIGN_IN, false),
        ("model", MODEL, false),
    ] {
        let sandbox = full_at_home(&format!("agy-failed-{case}"), &["acctA", "acctB"]);
        let turn = ended(&[error]);
        let shown = one_turn_on_b(&sandbox, &turn);
        let expected: Vec<_> = turn.iter().map(|line| line.replace("$ID", "2")).collect();
        assert_eq!(shown, expected, "{case}: the host sees the turn as it was");
        assert_eq!(home(&sandbox).as_deref(), Some("acctA"), "{case}");
        assert_eq!(blocked(&sandbox, "acctB"), limit, "{case}");

        has_room(&sandbox, "acctA");
        has_room(&sandbox, "acctB");
        assert!(resume(&sandbox).contains("ok from acctA"), "{case}");
    }
}

/// The account refused the model before. A failed prompt on it shows nothing that says otherwise, and an answer does.
#[test]
fn a_prompt_that_shows_only_an_error_leaves_the_refusal_of_its_model() {
    for (case, error) in [("quota", QUOTA), ("sign-in", SIGN_IN), ("model", MODEL)] {
        let sandbox = sandbox("agy-failed-refusal", &["acctA"]);
        let now = harness_switch::clock::now();
        let refused = (sandbox.store()).refuse_model(&AccountId::new("acctA"), "m", now);
        refused.expect("a refusal");
        let refused = || {
            let models = sandbox.usage_of("acctA").models;
            models.refused_at("m").is_some()
        };
        turns(&sandbox, "acctA", &ended(&[error]));
        let mut host = acp(&sandbox, "session/load");
        ask(&mut host, 2, "session/set_model");
        ask(&mut host, 3, "session/prompt");
        ask(&mut host, 4, "session/set_mode");
        assert!(refused(), "{case}");
        turns(&sandbox, "acctA", &ended(&["ok"]));
        ask(&mut host, 5, "session/prompt");
        host.finish();
        assert!(!refused(), "{case}");
    }
}

/// `acctB` answers the chat with `turn`, so the chat lives there from then on. `limit` says whether that used up its quota.
fn check_answered(case: &str, turn: &[String], limit: bool) {
    let sandbox = full_at_home("agy-answered", &["acctA", "acctB"]);
    one_turn_on_b(&sandbox, turn);
    assert_eq!(home(&sandbox).as_deref(), Some("acctB"), "{case}");
    assert_eq!(blocked(&sandbox, "acctB"), limit, "{case}");

    has_room(&sandbox, "acctA");
    has_room(&sandbox, "acctB");
    assert!(resume(&sandbox).contains("ok from acctB"), "{case}");
}

#[test]
fn a_chat_moves_with_an_answer_also_one_that_starts_with_a_warning_sign() {
    for said in [
        &["ok"][..],
        &["⚠ This deletes your files."],
        &["⚠ You have exhausted your quota on this model."],
        &["\n⚠ Careful.\n", "Stop first."],
        &["agy says: \n⚠ You have exhausted your quota on this model.\n"],
        &[QUOTA, "That is what agy says."],
    ] {
        check_answered(&format!("{said:?}"), &ended(said), false);
    }
}

#[test]
fn a_prompt_that_fails_after_an_answer_leaves_the_chat_on_the_account_that_answered() {
    let sandbox = full_at_home("agy-answered-then-failed", &["acctA", "acctB"]);
    turns(&sandbox, "acctB", &ended(&["ok"]));
    let mut host = acp(&sandbox, "session/load");
    ask(&mut host, 2, "session/prompt");
    turns(&sandbox, "acctB", &ended(&[MODEL]));
    ask(&mut host, 3, "session/prompt");
    host.finish();
    assert_eq!(home(&sandbox).as_deref(), Some("acctB"));
}

#[test]
fn a_chat_moves_with_a_part_of_an_answer_and_the_quota_that_ended_it_counts() {
    let thought = serde_json::json!({"content": {"type": "text", "text": "Let me see."}});
    let thought = update("agent_thought_chunk", &thought);
    let tool = serde_json::json!({"toolCallId": "t", "title": "ls", "kind": "read"});
    let tool = update("tool_call", &tool);
    for (work, error, limit) in [
        (says("Half of it."), QUOTA, true),
        (thought, QUOTA, true),
        (tool, MODEL, false),
    ] {
        check_answered(
            &work,
            &[vec![work.clone()], ended(&[error])].concat(),
            limit,
        );
    }
}

#[test]
fn an_update_that_is_no_work_of_the_model_does_not_turn_a_failure_into_an_answer() {
    let sandbox = full_at_home("agy-failed-updates", &["acctA", "acctB"]);
    let title = update("session_info_update", &serde_json::json!({"title": "hi"}));
    let commands = serde_json::json!({"availableCommands": []});
    let commands = update("available_commands_update", &commands);
    let turn = [
        title.clone(),
        commands,
        says(QUOTA),
        title,
        stops("end_turn"),
    ];
    one_turn_on_b(&sandbox, &turn);
    assert_eq!(home(&sandbox).as_deref(), Some("acctA"));
    assert!(blocked(&sandbox, "acctB"));
}

#[test]
fn after_a_failed_prompt_the_chat_moves_only_to_the_account_that_answers_it() {
    let sandbox = full_at_home("agy-failed-next", &["acctA", "acctB", "acctC"]);
    turns(&sandbox, "acctB", &ended(&[QUOTA]));
    turns(&sandbox, "acctC", &ended(&[MODEL]));
    let mut host = acp(&sandbox, "session/load");
    ask(&mut host, 2, "session/prompt");
    // The quota moves the session to the third account, which has yet to answer it.
    ask(&mut host, 3, "session/set_mode");
    assert_eq!(home(&sandbox).as_deref(), Some("acctA"));
    ask(&mut host, 4, "session/prompt");
    ask(&mut host, 5, "session/set_mode");
    assert_eq!(home(&sandbox).as_deref(), Some("acctA"));
    turns(&sandbox, "acctC", &ended(&["ok"]));
    ask(&mut host, 6, "session/prompt");
    assert_eq!(home(&sandbox).as_deref(), Some("acctC"));
    // It has answered by now, so a later failure there takes nothing back.
    turns(&sandbox, "acctC", &ended(&[SIGN_IN]));
    ask(&mut host, 7, "session/set_mode");
    ask(&mut host, 8, "session/prompt");
    assert_eq!(home(&sandbox).as_deref(), Some("acctC"));
    let (lines, status) = host.finish();

    assert_eq!(status.code(), Some(0), "{lines:#?}");
    let answered: Vec<_> = lines.iter().map(|line| id_of(line)).collect();
    let answered: Vec<_> = answered.iter().filter(|id| !id.is_null()).collect();
    assert_eq!(answered, [1, 2, 3, 4, 5, 6, 7, 8], "{lines:#?}");
    let got = ["acctA", "acctB", "acctC"].map(|account| prompts(&sandbox, account));
    assert_eq!(got, [0, 1, 3], "each prompt reached one account");
}

#[test]
fn a_new_chat_whose_first_prompt_failed_lives_nowhere_until_an_account_answers_it() {
    let sandbox = sandbox("agy-failed-new", &["acctA", "acctB"]);
    turns(&sandbox, "acctA", &ended(&[QUOTA]));
    let mut host = acp(&sandbox, "session/new");
    ask(&mut host, 2, "session/prompt");
    ask(&mut host, 3, "session/set_mode");
    assert_eq!(home(&sandbox), None);
    assert!(blocked(&sandbox, "acctA"));
    ask(&mut host, 4, "session/prompt");
    assert_eq!(home(&sandbox).as_deref(), Some("acctB"));
    host.finish();
    let got = ["acctA", "acctB"].map(|account| prompts(&sandbox, account));
    assert_eq!(got, [1, 1]);
}

#[test]
fn a_cancelled_prompt_that_ran_into_the_quota_ends_as_cancelled_and_runs_nowhere_else() {
    for reason in ["end_turn", "cancelled"] {
        let accounts = ["acctA", "acctB", "acctC"];
        let sandbox = full_at_home("agy-failed-cancelled", &accounts);
        let turn = ["wait".to_owned(), says(QUOTA), stops(reason)];
        turns(&sandbox, "acctB", &turn);
        let mut host = acp(&sandbox, "session/load");
        host.send(&request(2, "session/prompt"));
        host.send(CANCEL);
        host.read_until("the prompt's end", |line| id_of(line) == 2);
        let (lines, status) = host.finish();

        assert_eq!(status.code(), Some(0), "{lines:#?}");
        let ends: Vec<_> = lines.iter().filter(|line| id_of(line) == 2).collect();
        assert_eq!(ends.len(), 1, "{lines:#?}");
        assert!(ends[0].contains(r#""stopReason":"cancelled""#), "{ends:?}");
        assert_eq!(home(&sandbox).as_deref(), Some("acctA"), "{reason}");
        assert!(blocked(&sandbox, "acctB"), "{reason}");
        let got = accounts.map(|account| prompts(&sandbox, account));
        assert_eq!(got, [0, 1, 0], "{reason}");
    }
}

#[test]
fn a_cancelled_prompt_neither_makes_up_for_a_failed_one_nor_repeats_its_limit() {
    let sandbox = full_at_home("agy-failed-then-cancelled", &["acctA", "acctB"]);
    turns(&sandbox, "acctB", &ended(&[QUOTA]));
    let mut host = acp(&sandbox, "session/load");
    ask(&mut host, 2, "session/prompt");
    assert!(blocked(&sandbox, "acctB"));
    has_room(&sandbox, "acctB");
    turns(&sandbox, "acctB", &["wait".to_owned(), stops("cancelled")]);
    host.send(&request(3, "session/prompt"));
    host.send(CANCEL);
    host.read_until("the prompt's end", |line| id_of(line) == 3);
    ask(&mut host, 4, "session/set_mode");
    host.finish();
    assert_eq!(home(&sandbox).as_deref(), Some("acctA"));
    assert!(!blocked(&sandbox, "acctB"));
    assert_eq!(prompts(&sandbox, "acctA"), 0);
}

/// The host sends its prompt without waiting for the load, so the CLI shows the history while the prompt is open.
#[test]
fn history_shown_before_the_load_is_answered_is_no_answer_to_a_prompt_sent_with_it() {
    for (prompt, expected) in [("2 fails", "acctA"), ("2 acts, 2 ended", "acctB")] {
        let sandbox = full_at_home("agy-failed-history", &["acctA", "acctB"]);
        sandbox.set_behavior("acctB", "scripted");
        let script = [String::new(), format!("1 acts, 1 ok, {prompt}")];
        sandbox.set_script("acctB", &script);
        let mut command = sandbox.wrapper(&[]);
        command.args(["agy", "acp"]);
        let mut host = Host::start(command);
        host.send(&request(1, "session/load"));
        host.send(&request(2, "session/prompt"));
        host.read_until("the prompt's end", |line| id_of(line) == 2);
        host.finish();
        assert_eq!(home(&sandbox).as_deref(), Some(expected), "{prompt}");
    }
}

#[test]
fn a_failed_prompt_takes_nothing_from_an_account_that_answered_the_chat_in_another_process() {
    let accounts = ["acctA", "acctB", "acctC"];
    for elsewhere in &accounts[1..] {
        let sandbox = full_at_home("agy-failed-elsewhere", &accounts);
        turns(&sandbox, "acctB", &ended(&[MODEL]));
        let mut host = acp(&sandbox, "session/load");
        assert_eq!(home(&sandbox).as_deref(), Some("acctA"));
        // Bindings have whole seconds, so this one is later.
        let later = harness_switch::clock::now() + 2;
        Sessions::new(&sandbox.state, "antigravity")
            .bind(CHAT, &AccountId::new(*elsewhere), later)
            .expect("the other process binds the chat");
        for id in [2, 3] {
            ask(&mut host, id, "session/prompt");
            assert_eq!(home(&sandbox).as_deref(), Some(*elsewhere));
        }
        host.finish();
    }
}

/// `acctB` works on a prompt that the host cancels, and then runs out in another request.
#[test]
fn work_on_a_prompt_that_a_move_cut_off_is_no_answer_of_the_next_account() {
    let accounts = ["acctA", "acctB", "acctC"];
    let sandbox = full_at_home("agy-failed-cut-off", &accounts);
    let out = r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32603,"message":"You have exhausted your quota on this model."}}"#;
    let wait = || "wait".to_owned();
    let turn = [says("Half of it."), wait(), wait(), out.to_owned()];
    turns(&sandbox, "acctB", &turn);
    turns(&sandbox, "acctC", &ended(&[MODEL]));
    let mut host = acp(&sandbox, "session/load");
    host.send(&request(2, "session/prompt"));
    host.read_until("the work", |line| line.contains("Half of it."));
    host.send(CANCEL);
    ask(&mut host, 3, "session/list");
    ask(&mut host, 4, "session/prompt");
    host.finish();
    assert_eq!(home(&sandbox).as_deref(), Some("acctA"));
    let got = accounts.map(|account| prompts(&sandbox, account));
    assert_eq!(got, [0, 1, 1]);
}

#[test]
fn a_chat_that_failed_on_its_own_account_keeps_it_while_another_one_takes_over() {
    let sandbox = sandbox("agy-failed-at-home", &["acctA", "acctB"]);
    assert!(resume(&sandbox).contains("ok from acctA"));
    turns(&sandbox, "acctA", &ended(&[QUOTA]));
    let mut host = acp(&sandbox, "session/load");
    ask(&mut host, 2, "session/prompt");
    ask(&mut host, 3, "session/set_mode");
    assert_eq!(home(&sandbox).as_deref(), Some("acctA"));
    ask(&mut host, 4, "session/prompt");
    let (lines, _) = host.finish();
    assert!(lines.iter().any(|line| line.contains("ok from acctB")));
    assert_eq!(home(&sandbox).as_deref(), Some("acctB"));
    let log = sandbox.decision_log();
    assert!(log.contains("switch from=acctA to=acctB"), "{log}");
    assert!(blocked(&sandbox, "acctA"));
}
