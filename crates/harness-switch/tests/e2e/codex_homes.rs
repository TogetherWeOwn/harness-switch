//! The chats of a `codex app-server` return to the account that last served them. In each test acctB is the one that a new
//! app server starts on.

use std::fs;

use harness_switch::clock;
use harness_switch::sessions::Sessions;
use harness_switch::usage::AccountId;
use serde_json::{Value, json};

use crate::codex::{
    FAR_RESET, INITIALIZE, answer_of, is_the_wrappers, json, request, requests_to, sandbox, turn,
    wait_for_note,
};
use crate::sandbox::{Host, Sandbox};
use crate::starts::starts;

const X: &str = "0b8f6a52-3d7e-4a19-8c24-6f1e9d7b5a30";
const Y: &str = "1c9f7b63-4e8f-4b2a-9d35-7a2f0e8c6b41";
/// The first thread that the stub starts in a process.
const NEW: &str = "01a2a402-0000-7000-8000-000000000100";

struct App {
    sandbox: Sandbox,
}

impl App {
    fn new(name: &str) -> Self {
        let sandbox = sandbox(name);
        sandbox.prefer("acctB");
        Self { sandbox }
    }

    /// With `chat` last served by `account`, a day ago.
    fn with(self, chat: &str, account: &str) -> Self {
        let at = clock::now() - 86_400;
        self.sessions()
            .bind(chat, &AccountId::new(account), at)
            .expect("bind");
        self
    }

    fn sessions(&self) -> Sessions {
        Sessions::new(&self.sandbox.state, "codex")
    }

    fn home_of(&self, chat: &str) -> Option<String> {
        let binding = self.sessions().get(chat)?;
        Some(binding.account.to_string())
    }

    fn start(&self) -> Host {
        self.start_with(INITIALIZE)
    }

    fn start_with(&self, initialize: &str) -> Host {
        let mut command = self.sandbox.wrapper(&[]);
        let stderr = fs::File::create(self.sandbox.fake_dir.join("stderr")).expect("stderr");
        command.args(["codex", "app-server"]).stderr(stderr);
        let mut host = Host::start(command);
        host.send(initialize);
        host.send(r#"{"method":"initialized"}"#);
        host
    }

    fn log(&self) -> String {
        self.sandbox.decision_log()
    }

    fn changes(&self) -> usize {
        self.log().matches("switch from=").count()
    }

    fn block(&self, file: &str) -> std::path::PathBuf {
        let path = self.sandbox.fake_dir.join(file);
        fs::write(&path, "").expect("block");
        path
    }

    /// The ids of the host's requests that reached the account, in order.
    fn ids_on(&self, account: &str) -> Vec<u64> {
        let got = requests_to(&self.sandbox, account);
        got.iter().filter_map(|line| line["id"].as_u64()).collect()
    }

    /// Each of the host's requests got one answer, from the one process that had its chat.
    fn assert_answered_once(&self, host: &Host, ids: impl IntoIterator<Item = u64>) {
        let seen = json(&host.seen);
        for id in ids {
            let answers = seen.iter().filter(|line| line["id"] == id).count();
            assert_eq!(answers, 1, "{id}: {seen:#?}");
        }
        assert_eq!(seen.iter().find(|line| is_the_wrappers(line)), None);
        assert_eq!(self.sandbox.fake_note("overlap"), "");
    }
}

fn resume(host: &mut Host, id: u32, chat: &str) -> Value {
    host.send(&request(id, "thread/resume", json!({"threadId": chat})));
    answer_of(host, id)
}

/// The account that answers a prompt, or `None` when the turn fails.
fn prompt(host: &mut Host, id: u32, chat: &str, text: &str) -> Option<String> {
    end_of(host, chat, |host| host.send(&turn(id, chat, text)))
}

fn end_of(host: &mut Host, chat: &str, send: impl FnOnce(&mut Host)) -> Option<String> {
    let from = host.seen.len();
    send(host);
    host.read_until("the end of the turn", |line| {
        line.contains("turn/completed") && line.contains(chat)
    });
    json(&host.seen[from..]).iter().find_map(|line| {
        let text = line["params"]["delta"].as_str()?;
        text.strip_prefix("ok from ").map(str::to_owned)
    })
}

#[test]
fn a_chat_returns_to_its_account_after_a_restart_while_another_one_ranks_first() {
    let app = App::new("homes-restart");
    app.sandbox.prefer("acctA");
    let mut host = app.start();
    host.send(&request(2, "thread/start", json!({})));
    answer_of(&mut host, 2);
    assert_eq!(app.home_of(NEW), None, "no account has served it");
    assert_eq!(prompt(&mut host, 3, NEW, "hi").as_deref(), Some("acctA"));
    assert_eq!(host.finish().1.code(), Some(0));
    assert_eq!(app.home_of(NEW).as_deref(), Some("acctA"));

    app.sandbox.prefer("acctB");
    let mut host = app.start();
    resume(&mut host, 4, NEW);
    assert_eq!(prompt(&mut host, 5, NEW, "hi").as_deref(), Some("acctA"));
    app.assert_answered_once(&host, [1, 4, 5]);
    assert_eq!(app.ids_on("acctB"), [1], "it never got the chat");
    let log = app.log();
    let stay = format!("stay account=acctA session={NEW}");
    assert!(log.contains(&stay), "{log}");
    assert!(log.contains("switch from=acctB to=acctA chats=0"), "{log}");
    assert_eq!(host.finish().1.code(), Some(0));
}

#[test]
fn a_copy_of_a_chat_starts_on_the_account_of_that_chat() {
    let app = App::new("homes-fork").with(X, "acctA");
    let mut host = app.start();
    host.send(&request(2, "thread/fork", json!({"threadId": X})));
    answer_of(&mut host, 2);
    assert_eq!(prompt(&mut host, 3, NEW, "hi").as_deref(), Some("acctA"));
    assert_eq!(app.home_of(NEW).as_deref(), Some("acctA"));
}

#[test]
fn a_chat_whose_home_cannot_serve_it_goes_by_the_ranking() {
    let a = AccountId::new("acctA");
    for (why, home, next) in [
        ("account-spent", "acctA", "acctB"),
        ("account-disabled", "acctA", "acctB"),
        ("account-signed-out", "acctA", "acctB"),
        ("account-lacks-model", "acctA", "acctB"),
        // acctB is only preferred for new chats.
        ("account-gone", "acctZ", "acctA"),
    ] {
        let app = App::new("homes-out").with(X, home);
        let store = app.sandbox.store();
        let models = |id: &str| [(id.to_owned(), id.to_owned())].into();
        match why {
            "account-spent" => {
                let full = [("primary", 1.0, FAR_RESET)];
                app.sandbox.seed("acctA", &full, Some(FAR_RESET));
            }
            "account-disabled" => {
                store.set_disabled_by_user(&a, true).expect("disable");
            }
            "account-signed-out" => {
                app.sandbox.set_behavior("acctA", "signed-out");
                store.sign_out(&a, clock::now()).expect("sign out");
            }
            "account-lacks-model" => {
                let now = clock::now();
                let b = AccountId::new("acctB");
                store.record_models(&a, models("other"), now).expect("list");
                store.record_models(&b, models("m"), now).expect("list");
            }
            _ => {}
        }
        let mut host = app.start();
        let params = json!({"threadId": X, "model": "m"});
        host.send(&request(2, "thread/resume", params));
        answer_of(&mut host, 2);
        assert_eq!(app.home_of(X).as_deref(), Some(home), "{why}: only opened");
        let by = prompt(&mut host, 3, X, "hi");
        assert_eq!(by.as_deref(), Some(next), "{why}");
        assert_eq!(app.home_of(X).as_deref(), Some(next), "{why}: served");
        let (log, pick) = (app.log(), format!("pick account={next} reason={why} "));
        assert!(log.contains(&pick), "{why}: {log}");
        assert_eq!(app.changes(), usize::from(next == "acctA"), "{why}");
        app.assert_answered_once(&host, [1, 2, 3]);
    }
}

#[test]
fn the_first_of_two_chats_with_different_homes_decides_for_both() {
    for pipelined in [false, true] {
        for (first, second, account) in [(X, Y, "acctA"), (Y, X, "acctB")] {
            let app = App::new("homes-mixed").with(X, "acctA").with(Y, "acctB");
            let mut host = app.start();
            if pipelined {
                for (id, chat) in [(2, first), (3, second)] {
                    host.send(&request(id, "thread/resume", json!({"threadId": chat})));
                }
                answer_of(&mut host, 3);
            } else {
                resume(&mut host, 2, first);
                resume(&mut host, 3, second);
            }
            for (id, chat) in [(4, first), (5, second)] {
                assert_eq!(prompt(&mut host, id, chat, "hi").as_deref(), Some(account));
            }
            app.assert_answered_once(&host, 1..=5);
            assert_eq!(app.changes(), usize::from(account == "acctA"));
            assert_eq!(host.finish().1.code(), Some(0));
            // From here on both live there.
            let mut host = app.start();
            for (id, chat) in [(6, second), (7, first)] {
                resume(&mut host, id, chat);
                assert_eq!(
                    prompt(&mut host, id + 10, chat, "hi").as_deref(),
                    Some(account)
                );
            }
        }
    }
}

#[test]
fn an_open_chat_keeps_its_process_and_a_closed_one_does_not() {
    let app = App::new("homes-closed").with(X, "acctA").with(Y, "acctB");
    let mut host = app.start();
    resume(&mut host, 2, Y);
    host.send(&turn(3, Y, "wait"));
    answer_of(&mut host, 3);
    resume(&mut host, 4, X);
    assert_eq!(app.changes(), 0);
    for (id, chat) in [(5, X), (6, Y)] {
        host.send(&request(
            id,
            "thread/unsubscribe",
            json!({"threadId": chat}),
        ));
        host.read_until("its end", |line| line.contains("thread/closed"));
    }
    resume(&mut host, 7, X);
    assert_eq!(prompt(&mut host, 8, X, "hi").as_deref(), Some("acctA"));
    assert_eq!(app.changes(), 1);
    app.assert_answered_once(&host, 1..=8);
}

#[test]
fn requests_around_the_first_resume_keep_their_order_and_get_one_answer_each() {
    let app = App::new("homes-pipelined").with(X, "acctA");
    let list = app.block("acctB.slow-list");
    let slow = app.block("acctA.slow");
    let mut host = app.start();
    host.send(&request(2, "model/list", json!({})));
    host.send(&request(3, "thread/resume", json!({"threadId": X})));
    host.send(&request(4, "model/list", json!({})));
    wait_for_note(&app.sandbox, "acctB.lists");
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert_eq!(app.sandbox.fake_note("acctA.args"), "", "one still runs");
    fs::remove_file(list).expect("answer");
    wait_for_note(&app.sandbox, "acctA.starting");
    host.send(&turn(5, X, "hi"));
    host.send(&request(6, "model/list", json!({})));
    std::thread::sleep(std::time::Duration::from_millis(100));
    fs::remove_file(slow).expect("go on");
    answer_of(&mut host, 6);
    app.assert_answered_once(&host, 1..=6);
    assert_eq!(app.ids_on("acctB"), [1, 2]);
    assert_eq!(app.ids_on("acctA"), [3, 4, 5, 6]);
}

#[test]
fn a_process_with_something_that_would_not_come_along_stays() {
    let app = App::new("homes-kept").with(X, "acctA");
    let mut host = app.start();
    host.send(&request(2, "process/spawn", json!({})));
    resume(&mut host, 3, X);
    assert_eq!(prompt(&mut host, 4, X, "hi").as_deref(), Some("acctB"));
    assert_eq!(app.changes(), 0);
}

#[test]
fn only_an_answer_of_the_model_changes_a_chats_home() {
    let app = App::new("homes-failed").with(X, "acctA");
    let full = [("primary", 1.0, FAR_RESET)];
    app.sandbox.seed("acctA", &full, Some(FAR_RESET));
    let missing = app.block(&format!("{X}.missing"));
    let mut host = app.start();
    assert!(resume(&mut host, 2, X)["error"].is_object());
    assert_eq!(app.home_of(X).as_deref(), Some("acctA"));
    fs::remove_file(missing).expect("bring it back");
    resume(&mut host, 3, X);
    assert_eq!(prompt(&mut host, 4, X, "fail"), None);
    assert_eq!(app.home_of(X).as_deref(), Some("acctA"));
    assert_eq!(prompt(&mut host, 5, X, "hi").as_deref(), Some("acctB"));
    assert_eq!(app.home_of(X).as_deref(), Some("acctB"));

    host.send(&request(6, "thread/start", json!({})));
    let new = answer_of(&mut host, 6)["result"]["thread"]["id"].take();
    let new = new.as_str().expect("a thread");
    assert_eq!(prompt(&mut host, 7, new, "fail"), None);
    assert_eq!(app.home_of(new), None);
}

#[test]
fn a_chat_whose_model_its_account_refused_opens_on_an_account_that_may_have_it() {
    let app = App::new("homes-refused").with(X, "acctA");
    fs::write(app.sandbox.fake_dir.join("acctA.models"), "other\tOther").expect("models");
    let mut host = app.start();
    resume(&mut host, 2, X);
    let mut on_m: Value = serde_json::from_str(&turn(3, X, "hi")).expect("json");
    on_m["params"]["model"] = json!("m");
    let served = end_of(&mut host, X, |host| host.send(&on_m.to_string()));
    assert_eq!(served, None, "acctA has no such model");
    assert_eq!(app.home_of(X).as_deref(), Some("acctA"));
    assert_eq!(host.finish().1.code(), Some(0));

    let mut host = app.start();
    resume(&mut host, 4, X);
    let log = app.log();
    let pick = "pick account=acctB reason=account-lacks-model";
    assert!(log.contains(pick), "{log}");
    assert_eq!(prompt(&mut host, 5, X, "hi").as_deref(), Some("acctB"));
    assert_eq!(app.home_of(X).as_deref(), Some("acctB"));
}

#[test]
fn a_chat_on_its_running_account_moves_only_after_that_account_refuses_its_model() {
    let app = App::new("homes-running-refused").with(X, "acctB");
    fs::write(app.sandbox.fake_dir.join("acctB.models"), "other\tOther").expect("models");

    let mut host = app.start();
    resume(&mut host, 2, X);
    assert_eq!(app.changes(), 0, "a healthy resume keeps the process");
    let mut on_m: Value = serde_json::from_str(&turn(3, X, "hi")).expect("json");
    on_m["params"]["model"] = json!("m");
    assert_eq!(
        end_of(&mut host, X, |host| host.send(&on_m.to_string())),
        None
    );
    assert_eq!(app.home_of(X).as_deref(), Some("acctB"));
    assert_eq!(host.finish().1.code(), Some(0));

    let mut host = app.start();
    resume(&mut host, 4, X);
    let log = app.log();
    assert!(
        log.contains("pick account=acctA reason=account-lacks-model"),
        "{log}"
    );
    assert_eq!(app.changes(), 1, "{log}");
    assert_eq!(prompt(&mut host, 5, X, "go on").as_deref(), Some("acctA"));
    assert_eq!(host.finish().1.code(), Some(0));
}

#[test]
fn after_a_move_at_a_limit_the_home_follows_once_the_new_account_has_served_the_chat() {
    let app = App::new("homes-limit").with(X, "acctB");
    app.sandbox.set_behavior("acctB", "limited");
    let mut host = app.start();
    resume(&mut host, 2, X);
    assert_eq!(prompt(&mut host, 3, X, "hi"), None);
    assert_eq!(app.changes(), 1, "{}", app.log());
    assert_eq!(app.home_of(X).as_deref(), Some("acctB"), "only moved");
    assert_eq!(prompt(&mut host, 4, X, "go on").as_deref(), Some("acctA"));
    assert_eq!(host.finish().1.code(), Some(0));
    assert_eq!(app.home_of(X).as_deref(), Some("acctA"));

    // acctB has room again and ranks first.
    app.sandbox.set_behavior("acctB", "ok");
    let limit = app.sandbox.store().file(&AccountId::new("acctB"));
    fs::remove_file(limit).expect("end the limit");
    app.sandbox.write_config(&["acctA", "acctB"]);
    let mut host = app.start();
    resume(&mut host, 5, X);
    assert_eq!(prompt(&mut host, 6, X, "hi").as_deref(), Some("acctA"));
    assert_eq!(app.changes(), 2, "back from acctB");
}

#[test]
fn an_empty_resume_path_does_not_prevent_a_move_at_the_limit() {
    for path in [None, Some(Value::Null), Some(json!(""))] {
        let app = App::new("resume-path-limit");
        let mut host = app.start();
        host.send(&request(2, "thread/start", json!({})));
        assert_eq!(answer_of(&mut host, 2)["result"]["thread"]["id"], NEW);
        assert_eq!(prompt(&mut host, 3, NEW, "save").as_deref(), Some("acctB"));
        assert_eq!(host.finish().1.code(), Some(0));
        app.sandbox.set_behavior("acctB", "limited");
        let mut host = app.start();
        assert_eq!(resume(&mut host, 2, NEW)["result"]["thread"]["id"], NEW);

        let mut params = json!({"threadId": NEW});
        if let Some(path) = &path {
            params["path"] = path.clone();
        }
        host.send(&request(4, "thread/resume", params));
        assert_eq!(answer_of(&mut host, 4)["result"]["thread"]["id"], NEW);
        assert_eq!(prompt(&mut host, 5, NEW, "hit quota"), None);
        assert_eq!(app.changes(), 1, "{path:?}: {}", app.log());
        assert!(app.ids_on("acctB").contains(&5));
        assert!(
            !app.ids_on("acctA").contains(&5),
            "the failed turn replayed"
        );
        assert_eq!(prompt(&mut host, 6, NEW, "go on").as_deref(), Some("acctA"));
        app.assert_answered_once(&host, [2, 4, 5, 6]);
        assert_eq!(host.finish().1.code(), Some(0));
    }
}

#[test]
fn a_new_chat_opens_on_the_picked_account_and_holds_the_process_there() {
    let app = App::new("homes-new").with(X, "acctA");
    let mut host = app.start();
    host.send(&request(2, "thread/start", json!({})));
    answer_of(&mut host, 2);
    resume(&mut host, 3, X);
    assert_eq!(prompt(&mut host, 4, NEW, "hi").as_deref(), Some("acctB"));
    assert_eq!(app.home_of(NEW).as_deref(), Some("acctB"));
    assert_eq!(app.changes(), 0);
}

#[test]
fn a_chat_opens_on_the_first_account_when_its_own_does_not_start() {
    let app = App::new("homes-broken").with(X, "acctA").with(Y, "acctA");
    app.sandbox.set_behavior("acctA", "broken");
    let missing = app.block(&format!("{X}.missing"));
    let mut host = app.start();
    assert!(resume(&mut host, 2, X)["error"].is_object());
    fs::remove_file(missing).expect("bring it back");
    resume(&mut host, 3, X);
    assert_eq!(prompt(&mut host, 4, X, "hi").as_deref(), Some("acctB"));
    app.assert_answered_once(&host, 1..=4);
    let log = app.log();
    let skipped = "switch-skipped account=acctA reason=cannot-start";
    assert_eq!(log.matches(skipped).count(), 1, "tried once: {log}");
    assert_eq!(starts(&app.sandbox), [0, 1]);
    assert_eq!(host.finish().1.code(), Some(0));
}

#[test]
fn only_the_process_that_gets_the_prompt_counts_as_a_start() {
    let app = App::new("homes-starts").with(X, "acctA");
    let mut host = app.start();
    answer_of(&mut host, 1);
    assert_eq!(starts(&app.sandbox), [0, 1], "it can still get one");
    resume(&mut host, 2, X);
    assert_eq!(starts(&app.sandbox), [1, 0]);
    prompt(&mut host, 3, X, "hi");
    prompt(&mut host, 4, X, "hi");
    assert_eq!(starts(&app.sandbox), [1, 0]);
    assert_eq!(host.finish().1.code(), Some(0));
    assert_eq!(starts(&app.sandbox), [1, 0]);
}

#[test]
fn a_host_that_leaves_while_the_accounts_change_ends_the_app_server() {
    let app = App::new("homes-host-left").with(X, "acctA");
    let slow = app.block("acctA.slow");
    let mut host = app.start();
    host.send_all_and_close(vec![request(2, "thread/resume", json!({"threadId": X}))]);
    wait_for_note(&app.sandbox, "acctA.starting");
    fs::remove_file(slow).expect("go on");
    let (_, status) = host.wait();
    assert_eq!(status.code(), Some(0));
    assert_eq!(app.ids_on("acctA"), [2]);
    assert_eq!(app.home_of(X).as_deref(), Some("acctA"));
}

#[cfg(unix)]
#[test]
fn a_signal_while_the_accounts_change_ends_both() {
    use std::os::unix::process::ExitStatusExt;

    for (blocked, note) in [
        ("acctB.lingers", "acctB.lingering"),
        ("acctA.slow", "acctA.starting"),
    ] {
        let app = App::new("homes-signal").with(X, "acctA");
        app.block(blocked);
        let mut host = app.start();
        host.send(&request(2, "thread/resume", json!({"threadId": X})));
        wait_for_note(&app.sandbox, note);
        host.terminate_wrapper();
        let (_, status) = host.wait();
        assert_eq!(status.signal(), Some(15), "{blocked}: {status}");
        let got_it = app.ids_on("acctA").contains(&2) || app.ids_on("acctB").contains(&2);
        assert!(!got_it, "{blocked}: no process is left for the chat");
        if blocked == "acctB.lingers" {
            assert_eq!(app.sandbox.fake_note("acctA.args"), "", "none starts");
        }
        assert_eq!(app.home_of(X).as_deref(), Some("acctA"));
    }
}

#[test]
fn codex_catalog_keeps_models_and_efforts_when_their_account_hits_a_limit() {
    let app = App::new("catalog-limit");
    let astra = json!({
        "id": "astra", "model": "astra", "displayName": "Astra", "hidden": false,
        "supportedReasoningEfforts": [{"reasoningEffort": "ultra", "description": "Ultra"}]
    });
    let luna = json!({"id": "luna", "model": "luna", "displayName": "Luna", "hidden": false});
    let hidden = json!({"id":"internal","model":"internal","hidden":true});
    for (name, rows) in [
        ("acctA", json!([astra, luna, hidden])),
        ("acctB", json!([luna])),
    ] {
        let path = app.sandbox.fake_dir.join(format!("{name}.catalog"));
        fs::write(path, rows.to_string()).expect("catalog");
    }
    app.sandbox
        .seed("acctA", &[("primary", 1.0, FAR_RESET)], Some(FAR_RESET));
    for name in ["acctA", "acctB"] {
        app.sandbox
            .store()
            .list_again(&AccountId::new(name))
            .expect("refresh");
    }
    let mut host = app.start();
    host.send(&request(
        42,
        "model/list",
        json!({"cursor": null, "limit": 100}),
    ));
    let answer = answer_of(&mut host, 42);
    assert!(app.ids_on("acctB").contains(&42));
    let rows = answer["result"]["data"].as_array().expect("models");
    let ids: Vec<_> = rows
        .iter()
        .map(|row| row["id"].as_str().expect("model id"))
        .collect();
    assert!(ids.contains(&"astra"), "models during quota limit: {ids:?}");
    assert!(ids.contains(&"luna"));
    let row = rows.iter().find(|row| row["id"] == "astra").expect("Astra");
    assert_eq!(
        row["supportedReasoningEfforts"],
        astra["supportedReasoningEfforts"]
    );
    assert!(!ids.contains(&"internal"));
    host.send(&request(43, "model/list", json!({"includeHidden":true})));
    let all = answer_of(&mut host, 43);
    assert!(
        all["result"]["data"]
            .as_array()
            .expect("all models")
            .iter()
            .any(|r| r["id"] == "internal")
    );
    app.sandbox
        .store()
        .set_disabled_by_user(&AccountId::new("acctA"), true)
        .expect("disable");
    host.send(&request(44, "model/list", json!({})));
    assert_eq!(answer_of(&mut host, 44)["result"]["data"], json!([luna]));
    assert_eq!(host.finish().1.code(), Some(0));
}

#[test]
fn codex_catalog_routes_by_effort_and_reports_when_that_effort_is_out_of_quota() {
    for full in [false, true] {
        let app = App::new("catalog-effort");
        for (name, effort) in [("acctA", "ultra"), ("acctB", "high")] {
            let path = app.sandbox.fake_dir.join(format!("{name}.catalog"));
            let rows = json!([{
                "id": "m", "model": "m", "displayName": "M", "hidden": false,
                "supportedReasoningEfforts": [{"reasoningEffort": effort, "description": effort}]
            }]);
            fs::write(path, rows.to_string()).expect("catalog");
        }
        if full {
            app.sandbox
                .seed("acctA", &[("primary", 1.0, FAR_RESET)], Some(FAR_RESET));
        }
        for name in ["acctA", "acctB"] {
            app.sandbox
                .store()
                .list_again(&AccountId::new(name))
                .expect("refresh");
        }
        let mut host = app.start();
        host.send(&request(42, "model/list", json!({})));
        let answer = answer_of(&mut host, 42);
        let rows = answer["result"]["data"].as_array().expect("models");
        assert_eq!(rows.len(), 1);
        let efforts = rows[0]["supportedReasoningEfforts"]
            .as_array()
            .expect("efforts");
        for level in ["high", "ultra"] {
            assert!(
                efforts
                    .iter()
                    .any(|entry| entry["reasoningEffort"] == level),
                "{answer}"
            );
        }
        let params = json!({"model": "m", "config": {"model_reasoning_effort": "ultra"}});
        host.send(&request(43, "thread/start", params));
        let reply = answer_of(&mut host, 43);
        assert!(!app.ids_on("acctB").contains(&43), "{reply}");
        if full {
            let message = reply["error"]["message"].as_str().expect("limit");
            assert!(
                message.contains("usage limit") && message.contains("2100-01-01"),
                "{message}"
            );
            assert!(!app.ids_on("acctA").contains(&43));
            app.sandbox.seed(
                "acctA",
                &[("primary", 0.0, FAR_RESET)],
                Some(clock::now() - 1),
            );
            host.send(&request(
                45,
                "thread/start",
                json!({"model":"m","config":{"model_reasoning_effort":"ultra"}}),
            ));
            assert_eq!(answer_of(&mut host, 45)["result"]["thread"]["id"], NEW);
            assert_eq!(
                prompt(&mut host, 46, NEW, "after reset").as_deref(),
                Some("acctA")
            );
        } else {
            assert_eq!(reply["result"]["thread"]["id"], NEW);
            assert_eq!(prompt(&mut host, 44, NEW, "hi").as_deref(), Some("acctA"));
        }
        assert_eq!(host.finish().1.code(), Some(0));
    }
}

fn distinct_catalogs(name: &str) -> (App, Host) {
    let app = App::new(name);
    for (account, model) in [("acctA", "astra"), ("acctB", "luna")] {
        let path = app.sandbox.fake_dir.join(format!("{account}.catalog"));
        let rows = json!([{"id":model,"model":model,"hidden":false}]);
        fs::write(path, rows.to_string()).expect("catalog");
        app.sandbox
            .store()
            .list_again(&AccountId::new(account))
            .expect("refresh");
    }
    let mut host = app.start();
    host.send(&request(
        42,
        "model/list",
        json!({"includeHidden":null,"modelProvider":null}),
    ));
    let reply = answer_of(&mut host, 42);
    assert_eq!(reply["result"]["data"].as_array().expect("models").len(), 2);
    assert!(app.ids_on("acctB").contains(&42));
    (app, host)
}

#[test]
fn codex_catalog_preserves_page_bounds_with_nullable_hidden_flag() {
    let (_app, mut host) = distinct_catalogs("nullable-hidden");
    for (id, params) in [
        (43, json!({"limit":1,"includeHidden":null})),
        (44, json!({"cursor":"page-two","includeHidden":null})),
        (45, json!({"limit":1,"includeHidden":false})),
        (46, json!({"limit":1})),
    ] {
        host.send(&request(id, "model/list", params));
        assert_eq!(
            answer_of(&mut host, id)["result"]["data"],
            json!([{"id":"luna","model":"luna","hidden":false}])
        );
    }
    assert_eq!(host.finish().1.code(), Some(0));
}

#[test]
fn codex_catalog_leaves_provider_specific_results_alone() {
    let (app, mut host) = distinct_catalogs("provider-specific");
    let rows = json!([{"id":"custom-only","model":"custom-only"}]);
    fs::write(app.sandbox.fake_dir.join("acctB.catalog"), rows.to_string())
        .expect("custom catalog");
    host.send(&request(
        43,
        "model/list",
        json!({"modelProvider":"custom"}),
    ));
    assert_eq!(answer_of(&mut host, 43)["result"]["data"], rows);
    assert_eq!(host.finish().1.code(), Some(0));
}

fn custom_chat(name: &str) -> (App, Host) {
    let (app, mut host) = distinct_catalogs(name);
    host.send(&request(
        43,
        "thread/start",
        json!({"modelProvider":"custom","model":"astra"}),
    ));
    let reply = answer_of(&mut host, 43);
    assert_eq!(reply["result"]["modelProvider"], "custom");
    assert_eq!(reply["result"]["thread"]["id"], NEW);
    (app, host)
}

#[test]
fn codex_catalog_leaves_a_custom_providers_turn_on_its_account() {
    let (app, mut host) = custom_chat("custom-turn");
    let mut request: Value = serde_json::from_str(&turn(44, NEW, "hello")).expect("turn");
    request["params"]["model"] = "astra".into();
    host.send(&request.to_string());
    let reply = answer_of(&mut host, 44);
    assert!(reply["result"]["turn"].is_object(), "{reply}");
    host.read_until("turn completed", |line| line.contains("turn/completed"));
    assert!(app.ids_on("acctB").contains(&44));
    assert_eq!(host.finish().1.code(), Some(0));
}

#[test]
fn codex_catalog_leaves_a_custom_providers_settings_on_its_account() {
    let (app, mut host) = custom_chat("custom-settings");
    host.send(&request(
        44,
        "thread/settings/update",
        json!({"threadId":NEW,"model":"astra"}),
    ));
    let reply = answer_of(&mut host, 44);
    assert_eq!(reply["result"], json!({}), "{reply}");
    assert!(app.ids_on("acctB").contains(&44));
    assert_eq!(host.finish().1.code(), Some(0));
}

#[test]
fn codex_catalog_retries_a_refused_model_after_an_hour_only_when_needed() {
    for (age, other, full, expected) in [
        (3500, "astra", false, "acctB"),
        (3700, "astra", false, "acctB"),
        (3700, "luna", true, "acctB"),
        (3700, "luna", false, "acctA"),
        (3500, "luna", false, "acctA"),
    ] {
        let (app, host) = distinct_catalogs("refusal-fallback");
        assert_eq!(host.finish().1.code(), Some(0));
        let store = app.sandbox.store();
        let own = AccountId::new("acctB");
        let refused = clock::now() - age;
        store.refuse_model(&own, "luna", refused).expect("refusal");
        let rows = json!([{"id":other,"model":other,"hidden":false}]);
        fs::write(app.sandbox.fake_dir.join("acctA.catalog"), rows.to_string()).expect("catalog");
        for name in ["acctA", "acctB"] {
            store.list_again(&AccountId::new(name)).expect("refresh");
        }
        if full {
            app.sandbox
                .seed("acctA", &[("primary", 1.0, FAR_RESET)], Some(FAR_RESET));
        }
        let mut host = app.start();
        host.send(&request(50, "model/list", json!({})));
        answer_of(&mut host, 50);
        assert!(app.ids_on("acctB").contains(&50));
        assert_eq!(store.load(&own).models.refused_at("luna"), Some(refused));
        host.send(&request(51, "thread/start", json!({"model":"luna"})));
        let reply = answer_of(&mut host, 51);
        assert_eq!(reply["result"]["thread"]["id"], NEW, "{reply}");
        assert!(app.ids_on(expected).contains(&51));
        assert_eq!(
            prompt(&mut host, 52, NEW, "hello").as_deref(),
            Some(expected)
        );
        assert_eq!(host.finish().1.code(), Some(0));
    }
}

#[derive(Clone, Copy)]
enum ResumePath {
    Omitted,
    Null,
    Empty,
    Matching,
    Mismatch,
}

const VALID_RESUME_PATHS: [ResumePath; 4] = [
    ResumePath::Omitted,
    ResumePath::Null,
    ResumePath::Empty,
    ResumePath::Matching,
];

fn saved_resume(mut params: Value, restart: bool, path: ResumePath) {
    let app = App::new("saved-resume");
    for (account, model) in [("acctA", "n"), ("acctB", "m")] {
        fs::write(
            app.sandbox.fake_dir.join(format!("{account}.models")),
            format!("{model}\t{model}"),
        )
        .expect("models");
        app.sandbox
            .store()
            .list_again(&AccountId::new(account))
            .expect("refresh");
    }
    let init = request(
        1,
        "initialize",
        json!({"clientInfo":{"name":"t","version":"0"},"capabilities":{"experimentalApi":true}}),
    );
    let mut host = app.start_with(&init);
    host.send(&request(42, "thread/start", json!({"model":"m"})));
    let started = answer_of(&mut host, 42);
    let chat = started["result"]["thread"]["id"].as_str().expect("thread");
    assert_eq!(
        prompt(&mut host, 43, chat, "save").as_deref(),
        Some("acctB")
    );
    host.send(&request(
        45,
        "thread/read",
        json!({"threadId":chat,"includeTurns":false}),
    ));
    let read = answer_of(&mut host, 45);
    let thread = &read["result"]["thread"];
    assert_eq!(thread["status"]["type"], "idle");
    let rollout = thread["path"].as_str().expect("saved path");
    assert!(std::path::Path::new(rollout).is_file());
    match path {
        ResumePath::Omitted => (),
        ResumePath::Null => params["path"] = Value::Null,
        ResumePath::Empty => params["path"] = json!(""),
        ResumePath::Matching => params["path"] = json!(rollout),
        ResumePath::Mismatch => params["path"] = json!(format!("{rollout}.other")),
    }
    if restart {
        assert_eq!(host.finish().1.code(), Some(0));
        host = app.start_with(&init);
    }
    params["threadId"] = json!(chat);
    host.send(&request(44, "thread/resume", params.clone()));
    let reply = answer_of(&mut host, 44);
    if matches!(path, ResumePath::Mismatch) {
        assert_eq!(
            reply["error"]["message"], "rollout path mismatch",
            "{reply}"
        );
    } else {
        assert_eq!(reply["result"]["thread"]["id"], chat, "{reply}");
        if !restart {
            assert_eq!(reply["result"]["model"], "m");
        }
    }
    let expected = if restart { "acctA" } else { "acctB" };
    for account in ["acctA", "acctB"] {
        let received: Vec<_> = requests_to(&app.sandbox, account)
            .into_iter()
            .filter(|line| line["id"] == 44)
            .collect();
        if account == expected {
            assert_eq!(
                received,
                [json!({"id":44,"method":"thread/resume","params":params})]
            );
        } else {
            assert!(received.is_empty(), "{received:?}");
        }
    }
    assert_eq!(host.finish().1.code(), Some(0));
}

fn resume_overrides(path: ResumePath, restart: bool) {
    saved_resume(json!({"model":"n"}), restart, path);
    saved_resume(json!({"config":{"model":"n"}}), restart, path);
}

#[test]
fn a_subscribed_resume_ignores_model_overrides() {
    for path in VALID_RESUME_PATHS {
        resume_overrides(path, false);
    }
}

#[test]
fn a_subscribed_resume_leaves_path_validation_to_codex() {
    resume_overrides(ResumePath::Mismatch, false);
}

#[test]
fn a_cold_resume_routes_by_model_override() {
    for path in VALID_RESUME_PATHS {
        resume_overrides(path, true);
    }
}
