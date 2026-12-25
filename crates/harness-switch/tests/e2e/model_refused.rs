//! A chat's home cannot say which models it has and refuses the one the chat asks for. No prompt runs twice: the start that
//! was refused ends with the CLI's own message, and the next one goes to an account that may have the model.

use std::fs;

use harness_switch::clock;
use harness_switch::sessions::Sessions;
use harness_switch::usage::AccountId;

use crate::model_access::{
    CODEX_LARGE, CODEX_SMALL, CONVERSATION, LARGE, SMALL, acp, ask_again, lives_on_a, printed,
    request, run, sandbox, set_models,
};
use crate::sandbox::{Host, Sandbox};

/// One way to resume a chat, and what harness-switch knows of the models of its `acctA`.
struct Resume {
    name: &'static str,
    cli: &'static str,
    start: &'static [&'static str],
    list: List,
}

#[derive(PartialEq)]
enum List {
    /// The CLI could list none.
    None,
    /// The list names the model that the account refuses all the same.
    Wrong,
    /// Codex with an API key lists the models it ships with, which are not the account's.
    ApiKey,
    /// A home from `homes`, so harness-switch saw no login, and `agy` has no quota numbers that would show there was one.
    NoQuota,
}

const RESUMES: [Resume; 11] = [
    Resume {
        name: "codex-json",
        cli: "codex",
        start: &["codex", "exec", "--json", "resume", CONVERSATION],
        list: List::None,
    },
    Resume {
        name: "codex-text",
        cli: "codex",
        start: &["codex", "exec", "resume", CONVERSATION],
        list: List::None,
    },
    Resume {
        name: "codex-key-json",
        cli: "codex",
        start: &["codex", "exec", "--json", "resume", CONVERSATION],
        list: List::ApiKey,
    },
    Resume {
        name: "codex-key-text",
        cli: "codex",
        start: &["codex", "exec", "resume", CONVERSATION],
        list: List::ApiKey,
    },
    Resume {
        name: "codex-interactive",
        cli: "codex",
        start: &["codex", "resume", CONVERSATION],
        list: List::None,
    },
    Resume {
        name: "codex-wrong-json",
        cli: "codex",
        start: &["codex", "exec", "--json", "resume", CONVERSATION],
        list: List::Wrong,
    },
    Resume {
        name: "codex-wrong-text",
        cli: "codex",
        start: &["codex", "exec", "resume", CONVERSATION],
        list: List::Wrong,
    },
    Resume {
        name: "codex-wrong-interactive",
        cli: "codex",
        start: &["codex", "resume", CONVERSATION],
        list: List::Wrong,
    },
    Resume {
        name: "agy-json",
        cli: "antigravity",
        start: &[
            "agy",
            "-p",
            "hi",
            "--output-format",
            "json",
            "--conversation",
            CONVERSATION,
        ],
        list: List::None,
    },
    Resume {
        name: "agy-text",
        cli: "antigravity",
        start: &["agy", "-p", "hi", "--conversation", CONVERSATION],
        list: List::None,
    },
    Resume {
        name: "agy-no-quota-text",
        cli: "antigravity",
        start: &["agy", "-p", "hi", "--conversation", CONVERSATION],
        list: List::NoQuota,
    },
];

struct Chat {
    resume: &'static Resume,
    sandbox: Sandbox,
}

impl Resume {
    fn is_agy(&self) -> bool {
        self.cli == "antigravity"
    }

    /// Whether harness-switch reads what the CLI prints.
    fn is_read(&self) -> bool {
        self.name.ends_with("json")
    }

    /// The model that `acctA` refuses, as this CLI names it.
    fn refused(&self) -> &'static str {
        if self.is_agy() {
            "gemini-4-neon-low"
        } else {
            "gpt-6.3-astra"
        }
    }

    /// A model that both accounts have.
    fn shared(&self) -> &'static str {
        if self.is_agy() {
            "gemini-helium-low"
        } else {
            "gpt-6-luna"
        }
    }

    fn lists(&self) -> (&'static str, &'static str) {
        if self.is_agy() {
            (SMALL, LARGE)
        } else {
            (CODEX_SMALL, CODEX_LARGE)
        }
    }
}

impl Chat {
    /// A chat that lives on `acctA`, which refuses a model that `acctB` has.
    fn refused_on_a(resume: &'static Resume, test: &str) -> Self {
        let (_, large) = resume.lists();
        let own = [List::ApiKey, List::Wrong].contains(&resume.list);
        let own = own.then_some(large);
        let plans = [("acctA", own), ("acctB", Some(large))];
        let sandbox = sandbox(&format!("{test}-{}", resume.name), resume.cli, &plans);
        if resume.list == List::ApiKey {
            fs::write(sandbox.fake_dir.join("acctA.api-key"), "").expect("key");
        }
        if resume.list == List::NoQuota {
            fs::write(sandbox.fake_dir.join("acctA.no-quota"), "").expect("no quota");
            let record = sandbox.store().file(&AccountId::new("acctA"));
            fs::remove_file(record).expect("a record of its login");
        }
        lives_on_a(&sandbox);
        let chat = Self { resume, sandbox };
        chat.a_refuses(true);
        chat
    }

    fn a_refuses(&self, refuses: bool) {
        let refused = if refuses { self.resume.refused() } else { "" };
        fs::write(self.sandbox.fake_dir.join("acctA.refuses"), refused).expect("refuses");
        let lists = self.sandbox.fake_dir.join("acctA.models").exists();
        if !refuses && self.resume.is_agy() && lists {
            set_models(&self.sandbox, "acctA", self.resume.lists().1);
        }
    }

    fn resume_on(&self, model: Option<&str>) -> Ran {
        for account in ["acctA", "acctB"] {
            let _ = fs::remove_file(self.sandbox.fake_dir.join(format!("{account}.ran")));
        }
        let named = model.map_or(Vec::new(), |model| match self.resume.is_agy() {
            true => vec!["--model", model],
            false => vec!["-m", model],
        });
        // Codex takes the prompt last.
        let prompt: &[&str] = if self.resume.is_agy() { &[] } else { &["hi"] };
        let (cli, rest) = self.resume.start.split_at(1);
        let args = [cli, rest, &named, prompt].concat();
        let output = run(&self.sandbox, &args);
        let said = printed(&output);
        let on = ["acctA", "acctB"].into_iter().filter(|account| {
            said.contains(&format!("ok from {account}"))
                || said.contains(&format!("acct={account}"))
        });
        let served_by: Vec<_> = on.collect();
        assert!(served_by.len() < 2, "{}: {said}", self.resume.name);
        let got = |account: &str| {
            let args = self.sandbox.fake_note(&format!("{account}.ran"));
            args.contains(CONVERSATION)
        };
        Ran {
            served_by: served_by.first().copied(),
            got_by: ["acctA", "acctB"]
                .into_iter()
                .filter(|it| got(it))
                .collect(),
            said,
        }
    }

    fn home(&self) -> String {
        let sessions = Sessions::new(&self.sandbox.state, self.resume.cli);
        sessions
            .get(CONVERSATION)
            .expect("a home")
            .account
            .to_string()
    }

    /// Resumes on the model that `acctA` refuses, which shows its CLI's own message and gives the prompt to nobody else.
    #[track_caller]
    fn is_refused_on_a(&self) {
        let ran = self.resume_on(Some(self.resume.refused()));
        assert_eq!(ran.served_by, None, "{}: {}", self.resume.name, ran.said);
        assert_eq!(ran.got_by, ["acctA"], "{}: {}", self.resume.name, ran.said);
        let words = [
            "is not supported when using Codex",
            "does not exist or you do not have access",
            "is not recognized as a known model",
        ];
        let said = |words: &&str| ran.said.contains(*words);
        assert!(words.iter().any(said), "{}: {}", self.resume.name, ran.said);
        assert_eq!(self.home(), "acctA", "{}", self.resume.name);
        // `agy` had a list to refuse the model by. Nobody read its text, but it still has the list.
        if self.resume.is_agy() && self.resume.name.ends_with("-text") {
            set_models(&self.sandbox, "acctA", self.resume.lists().0);
        }
    }

    #[track_caller]
    fn is_served_by(&self, account: &str, model: Option<&str>) {
        let ran = self.resume_on(model);
        let name = self.resume.name;
        assert_eq!(ran.served_by, Some(account), "{name}: {}", ran.said);
        assert_eq!(ran.got_by, [account], "{name}: {}", ran.said);
    }

    /// Makes the next start list the models of both accounts again. What an account refused stays on file.
    fn lists_are_due(&self) {
        for account in ["acctA", "acctB"] {
            let account = AccountId::new(account);
            let due = self.sandbox.store().list_again(&account);
            due.expect("list again");
        }
    }

    /// How often harness-switch had Codex say how the chat's last turn on `acctA` ended.
    fn asked_a(&self) -> usize {
        self.sandbox.fake_note("acctA.asked").lines().count()
    }

    /// Puts what the wrapper noted of refused models an hour and more back.
    fn an_hour_later(&self) {
        let file = self.sandbox.store().file(&AccountId::new("acctA"));
        let text = fs::read_to_string(&file).expect("state");
        let mut state: serde_json::Value = serde_json::from_str(&text).expect("json");
        let refused = state["models"]["refused"].as_object_mut();
        for at in refused.expect("a refused model").values_mut() {
            *at = (at.as_i64().expect("a time") - 3_700).into();
        }
        fs::write(&file, state.to_string()).expect("write");
    }
}

/// What one start did: who answered, who got the prompt and all that came to the terminal.
struct Ran {
    served_by: Option<&'static str>,
    got_by: Vec<&'static str>,
    said: String,
}

#[test]
fn the_next_resume_after_a_refused_model_goes_to_the_account_that_has_it() {
    for resume in &RESUMES {
        let chat = Chat::refused_on_a(resume, "refused-next");
        chat.is_refused_on_a();
        chat.is_served_by("acctB", Some(resume.refused()));
        assert_eq!(chat.home(), "acctB", "{}", resume.name);
        // It lives there now, for its other models too.
        chat.is_served_by("acctB", Some(resume.shared()));
        chat.is_served_by("acctB", Some(resume.refused()));
    }
}

/// `codex exec resume` goes on with the session's last model, also when the config names another.
#[test]
fn a_codex_resume_that_names_no_model_leaves_the_account_that_refused_the_last_one() {
    for resume in RESUMES.iter().filter(|resume| !resume.is_agy()) {
        let chat = Chat::refused_on_a(resume, "refused-unnamed");
        chat.is_refused_on_a();
        chat.is_served_by("acctB", None);
        assert_eq!(chat.home(), "acctB", "{}", resume.name);
    }
}

#[test]
fn a_refused_model_keeps_the_chat_at_home_for_its_other_models() {
    for resume in &RESUMES {
        let chat = Chat::refused_on_a(resume, "refused-other");
        chat.is_refused_on_a();
        for _ in 0..2 {
            chat.is_served_by("acctA", Some(resume.shared()));
            chat.is_served_by("acctA", None);
        }
        assert_eq!(chat.home(), "acctA", "{}", resume.name);
        chat.is_served_by("acctB", Some(resume.refused()));
    }
}

#[test]
fn an_account_that_fails_a_refused_model_does_not_become_the_chats_home() {
    for resume in &RESUMES {
        let chat = Chat::refused_on_a(resume, "refused-failed");
        chat.is_refused_on_a();
        chat.sandbox.set_behavior("acctB", "failing");
        for _ in 0..2 {
            let ran = chat.resume_on(Some(resume.refused()));
            assert_eq!(ran.served_by, None, "{}: {}", resume.name, ran.said);
            assert_eq!(ran.got_by, ["acctB"], "{}: {}", resume.name, ran.said);
            assert_eq!(chat.home(), "acctA", "{}", resume.name);
        }
        chat.is_served_by("acctA", Some(resume.shared()));
        chat.sandbox.set_behavior("acctB", "ok");
        assert_eq!(chat.home(), "acctA", "{}", resume.name);
    }
}

/// What the service or the CLI says when the account may well have the model.
#[test]
fn a_failure_that_is_no_refusal_of_the_account_keeps_the_chat_at_home() {
    for resume in &RESUMES {
        let chat = Chat::refused_on_a(resume, "refused-transient");
        chat.a_refuses(false);
        let failures: &[&str] = if resume.is_agy() {
            &["listless"]
        } else {
            &[
                "Selected model is at capacity. Please try a different model.",
                "exceeded retry limit, last status: 429 Too Many Requests",
                "unexpected status 404 Not Found: no such route",
                "rate limit exceeded: The model `gpt-6.3-astra` is busy",
            ]
        };
        for failure in failures {
            let fails = chat.sandbox.fake_dir.join("acctA.fails");
            match resume.is_agy() {
                true => chat.sandbox.set_behavior("acctA", failure),
                false => fs::write(&fails, failure).expect("fails"),
            }
            for _ in 0..2 {
                let ran = chat.resume_on(Some(resume.refused()));
                assert_eq!(ran.got_by, ["acctA"], "{failure}: {}", ran.said);
                assert_eq!(ran.served_by, None, "{failure}: {}", ran.said);
            }
            let _ = fs::remove_file(&fails);
            chat.sandbox.set_behavior("acctA", "ok");
        }
        chat.is_served_by("acctA", Some(resume.refused()));
    }
}

#[test]
fn an_account_that_gets_a_refused_model_later_serves_the_chat_again() {
    for resume in &RESUMES {
        let (_, large) = resume.lists();
        for how in ["a list", "a sign-in", "account enable"] {
            let chat = Chat::refused_on_a(resume, "refused-recovery");
            chat.is_refused_on_a();
            chat.sandbox.set_behavior("acctB", "failing");
            assert_eq!(chat.resume_on(Some(resume.refused())).got_by, ["acctB"]);
            chat.sandbox.set_behavior("acctB", "ok");
            chat.a_refuses(false);
            let account = AccountId::new("acctA");
            match how {
                "a list" if resume.list == List::ApiKey => continue,
                "a list" => {
                    // After a list that was wrong, it takes one without the model to show that the account got it.
                    if resume.list == List::Wrong {
                        set_models(&chat.sandbox, "acctA", resume.lists().0);
                        chat.lists_are_due();
                        run(&chat.sandbox, &["status", resume.cli]);
                    }
                    set_models(&chat.sandbox, "acctA", large);
                    ask_again(&chat.sandbox, "acctA");
                }
                "a sign-in" => {
                    let now = clock::now();
                    chat.sandbox
                        .store()
                        .sign_in(&account, now)
                        .expect("sign in");
                }
                _ => {
                    for change in ["disable", "enable"] {
                        let args = ["account", change, resume.cli, "acctA"];
                        assert!(run(&chat.sandbox, &args).status.success());
                    }
                }
            }
            chat.is_served_by("acctA", Some(resume.refused()));
            assert_eq!(chat.home(), "acctA", "{} {how}", resume.name);
        }
    }
}

/// Nothing says when an account with an API key gets a model. So an hour later it is asked again once no other has room, and
/// once it serves the model it counts as before.
#[test]
fn an_old_refusal_comes_last_and_ends_once_the_account_serves_the_model() {
    for resume in RESUMES.iter().filter(|resume| resume.is_read()) {
        let chat = Chat::refused_on_a(resume, "refused-old");
        chat.is_refused_on_a();
        chat.an_hour_later();
        chat.sandbox.set_behavior("acctB", "failing");
        let ran = chat.resume_on(Some(resume.refused()));
        assert_eq!(ran.got_by, ["acctB"], "{}: {}", resume.name, ran.said);

        let later = clock::now() + 9_000;
        chat.sandbox
            .seed("acctB", &[("seven_day", 1.0, later)], None);
        chat.a_refuses(false);
        chat.is_served_by("acctA", Some(resume.refused()));
        fs::remove_file(chat.sandbox.store().file(&AccountId::new("acctB"))).expect("forget");
        chat.sandbox.set_behavior("acctB", "ok");
        chat.is_served_by("acctA", Some(resume.refused()));
        assert_eq!(chat.home(), "acctA", "{}", resume.name);
    }
}

/// Nobody has the model, so the chat stays and its CLI says so.
#[test]
fn a_model_that_every_account_refuses_leaves_the_chat_at_home() {
    let codex_text = |resume: &Resume| !resume.is_agy() && resume.name.ends_with("-text");
    for resume in RESUMES
        .iter()
        .filter(|resume| resume.is_read() || codex_text(resume))
    {
        let chat = Chat::refused_on_a(resume, "refused-all");
        let b = chat.sandbox.fake_dir.join("acctB.refuses");
        fs::write(b, resume.refused()).expect("refuses");
        chat.is_refused_on_a();
        let ran = chat.resume_on(Some(resume.refused()));
        assert_eq!((ran.got_by, ran.served_by), (vec!["acctB"], None));
        assert_eq!(chat.home(), "acctA", "{}", resume.name);
        for _ in 0..2 {
            chat.is_refused_on_a();
        }
    }
}

/// The list is from before the plan changed, and the CLI cannot list the models now.
#[test]
fn a_refusal_counts_for_more_than_an_older_list() {
    for resume in RESUMES.iter().filter(|resume| resume.list != List::ApiKey) {
        let (_, large) = resume.lists();
        let chat = Chat::refused_on_a(resume, "refused-older-list");
        set_models(&chat.sandbox, "acctA", large);
        ask_again(&chat.sandbox, "acctA");
        chat.a_refuses(false);
        chat.is_served_by("acctA", Some(resume.refused()));
        fs::remove_file(chat.sandbox.fake_dir.join("acctA.models")).expect("no list");
        ask_again(&chat.sandbox, "acctA");
        chat.a_refuses(true);
        chat.is_refused_on_a();
        chat.is_served_by("acctB", Some(resume.refused()));
        assert_eq!(chat.home(), "acctB", "{}", resume.name);
    }
}

/// The CLI goes on to list what the account refused.
#[test]
fn a_renewed_list_does_not_hide_a_refusal() {
    for resume in RESUMES.iter().filter(|resume| resume.list == List::Wrong) {
        for named in [Some(resume.refused()), None] {
            let chat = Chat::refused_on_a(resume, "refused-renewed");
            chat.is_refused_on_a();
            chat.sandbox.set_behavior("acctB", "failing");
            for _ in 0..3 {
                chat.lists_are_due();
                let ran = chat.resume_on(named);
                assert_eq!(ran.got_by, ["acctB"], "{}: {}", resume.name, ran.said);
                assert_eq!(chat.home(), "acctA", "{}", resume.name);
            }
            chat.sandbox.set_behavior("acctB", "ok");
            chat.lists_are_due();
            chat.is_served_by("acctB", named);
            assert_eq!(chat.home(), "acctB", "{}", resume.name);
        }
    }
}

/// The first list to arrive can say that the account has got the model since. A wrong one costs one more refused start.
#[test]
fn the_first_list_after_a_refusal_ends_it_once() {
    for resume in RESUMES
        .iter()
        .filter(|resume| !resume.is_agy() && resume.list == List::None)
    {
        for is_wrong in [false, true] {
            let chat = Chat::refused_on_a(resume, "refused-first-list");
            chat.is_refused_on_a();
            chat.a_refuses(is_wrong);
            set_models(&chat.sandbox, "acctA", CODEX_LARGE);
            chat.lists_are_due();
            if is_wrong {
                chat.is_refused_on_a();
            }
            let account = if is_wrong { "acctB" } else { "acctA" };
            chat.is_served_by(account, Some(resume.refused()));
            assert_eq!(chat.home(), account, "{}", resume.name);
        }
    }
}

/// Codex takes a moment to say how a turn ended, so it is asked only when the chat could go elsewhere for it.
#[test]
fn codex_is_not_asked_for_a_turn_when_the_chat_has_nowhere_else_to_go() {
    for resume in RESUMES
        .iter()
        .filter(|resume| !resume.is_agy() && !resume.is_read())
    {
        let chat = Chat::refused_on_a(resume, "refused-asks");
        chat.a_refuses(false);
        let serves = |asked: usize, why: &str| {
            for _ in 0..2 {
                chat.is_served_by("acctA", Some(resume.refused()));
            }
            assert_eq!(chat.asked_a(), asked, "{} {why}", resume.name);
        };
        serves(1, "acctB may have the model");
        set_models(&chat.sandbox, "acctB", CODEX_SMALL);
        chat.lists_are_due();
        run(&chat.sandbox, &["status", "codex"]);
        serves(1, "acctB lacks the model");
        set_models(&chat.sandbox, "acctB", CODEX_LARGE);
        chat.lists_are_due();
        run(&chat.sandbox, &["account", "disable", "codex", "acctB"]);
        serves(1, "acctB is disabled");
    }
}

/// The chat goes on at home while no other account has the model. Once one does, what its home refused before it served the
/// model is no reason to leave.
#[test]
fn a_refusal_ends_once_the_account_serves_the_model_also_when_no_other_has_it() {
    for resume in RESUMES.iter().filter(|resume| !resume.is_agy()) {
        let chat = Chat::refused_on_a(resume, "refused-served");
        chat.is_refused_on_a();
        chat.sandbox.set_behavior("acctB", "failing");
        assert_eq!(chat.resume_on(Some(resume.refused())).got_by, ["acctB"]);
        chat.sandbox.set_behavior("acctB", "ok");
        chat.a_refuses(false);
        for models in [CODEX_SMALL, CODEX_LARGE] {
            set_models(&chat.sandbox, "acctB", models);
            chat.lists_are_due();
            for _ in 0..2 {
                chat.is_served_by("acctA", Some(resume.refused()));
            }
        }
        assert_eq!(chat.home(), "acctA", "{}", resume.name);
    }
}

/// Codex keeps the turn from before the last start, which can have failed before it began one. That turn can be a moment old
/// and another account's.
#[test]
fn an_earlier_refused_turn_says_nothing_of_the_last_start() {
    for resume in RESUMES
        .iter()
        .filter(|resume| !resume.is_agy() && !resume.is_read())
    {
        let chat = Chat::refused_on_a(resume, "refused-earlier");
        chat.is_refused_on_a();
        chat.sandbox.set_behavior("acctB", "failing");
        for _ in 0..2 {
            let ran = chat.resume_on(Some(resume.refused()));
            assert_eq!(ran.got_by, ["acctB"], "{}: {}", resume.name, ran.said);
        }
        let b = chat.sandbox.store().load(&AccountId::new("acctB"));
        let refused = b.models.refused_at(resume.refused());
        assert_eq!(refused, None, "{}", resume.name);
        chat.sandbox.set_behavior("acctB", "ok");
        chat.is_served_by("acctB", Some(resume.refused()));
    }
}

/// Another chat can put the account's sign-in in doubt. The CLI's check of that comes first, and then the question.
#[test]
fn a_refusal_counts_also_when_the_account_is_in_doubt() {
    for resume in RESUMES
        .iter()
        .filter(|resume| !resume.is_agy() && !resume.is_read())
    {
        let chat = Chat::refused_on_a(resume, "refused-in-doubt");
        chat.is_refused_on_a();
        let store = chat.sandbox.store();
        let account = AccountId::new("acctA");
        store.doubt(&account, clock::now()).expect("doubt");
        chat.is_served_by("acctB", Some(resume.refused()));
        assert_eq!(chat.home(), "acctB", "{}", resume.name);
        let after = store.load(&account);
        assert!(after.signed_out_at.is_none(), "{}", resume.name);
        assert!(after.models.refused_at(resume.refused()).is_some());
    }
}

/// A host names the model of a turn in its request.
#[test]
fn a_refused_model_of_an_app_server_turn_counts_for_the_next_start() {
    let plans = [("acctA", None), ("acctB", Some(CODEX_LARGE))];
    let sandbox = sandbox("refused-app-server", "codex", &plans);
    sandbox.prefer("acctA");
    fs::write(sandbox.fake_dir.join("acctA.refuses"), "gpt-6.3-astra").expect("refuses");
    let turn = r#"{"id":5,"method":"turn/start","params":{"threadId":"t","model":"gpt-6.3-astra","input":[]}}"#;
    let mut command = sandbox.wrapper(&[]);
    command.args(["codex", "app-server"]);
    let mut host = crate::sandbox::Host::start(command);
    host.send(turn);
    host.read_until("the end of the turn", |line| {
        line.contains("turn/completed")
    });
    host.finish();
    let state = fs::read_to_string(sandbox.store().file(&AccountId::new("acctA"))).expect("state");
    assert!(state.contains(r#""refused":{"gpt-6.3-astra":"#), "{state}");
}

/// A run that nobody read can also have been away from home. Then the account it ran on is the one to ask.
#[test]
fn a_refusal_that_nobody_read_away_from_home_counts_for_the_account_that_refused() {
    let resume = &RESUMES[3];
    assert_eq!(resume.name, "codex-key-text");
    let plans = [("acctA", None), ("acctB", None), ("acctC", None)];
    let sandbox = sandbox("refused-away", resume.cli, &plans);
    lives_on_a(&sandbox);
    for account in ["acctA", "acctB"] {
        let refuses = sandbox.fake_dir.join(format!("{account}.refuses"));
        fs::write(refuses, resume.refused()).expect("refuses");
    }
    let mut args = resume.start.to_vec();
    args.extend(["-m", resume.refused(), "hi"]);
    let ran: Vec<_> = (0..4).map(|_| printed(&run(&sandbox, &args))).collect();
    assert!(ran[0].contains("is not supported"), "{}", ran[0]);
    assert!(ran[1].contains("is not supported"), "{}", ran[1]);
    assert!(ran[2].contains("acct=acctC"), "{}", ran[2]);
    assert!(ran[3].contains("acct=acctC"), "{}", ran[3]);
}

#[test]
fn status_names_the_models_that_an_account_refused() {
    let resume = &RESUMES[0];
    let chat = Chat::refused_on_a(resume, "refused-status");
    chat.is_refused_on_a();
    let table = printed(&run(&chat.sandbox, &["status", "codex"]));
    let line =
        "acctA: it refused gpt-6.3-astra, so a start that names one uses the other accounts first";
    assert!(table.lines().any(|it| it == line), "{table}");
    let json = printed(&run(&chat.sandbox, &["status", "codex", "--json"]));
    let json: serde_json::Value = serde_json::from_str(&json).expect("json");
    let accounts = &json["clis"][0]["accounts"];
    assert_eq!(accounts[0]["refused_models"][0], "gpt-6.3-astra");
    assert!(accounts[1]["refused_models"].is_null());
}

const NEON: &str = "gemini-4-neon-low";
const HELIUM: &str = "gemini-helium-low";
/// Another session that `agy acp` can have open.
const OTHER: &str = "7d1c0a52-90be-4f0e-8f0c-2b6f4e1f3a11";

/// A request to `agy acp`: its method, its session and the rest of its parameters.
type Request = (&'static str, &'static str, String);

fn load(session: &'static str) -> Request {
    ("session/load", session, r#""cwd":"/w""#.to_owned())
}

fn set(session: &'static str, model: &str) -> Request {
    let model = format!(r#""modelId":"{model}""#);
    ("session/set_model", session, model)
}

fn option(name: &str, value: &str) -> Request {
    let option = format!(r#""configId":"{name}","value":"{value}""#);
    ("session/set_config_option", CONVERSATION, option)
}

fn prompt(session: &'static str) -> Request {
    ("session/prompt", session, r#""prompt":[]"#.to_owned())
}

/// Which models an account still counts as refused after these requests to its `agy acp`. It refused two before, and has two
/// sessions open. Each request has the number of its place from 1 on as its id, and what the CLI answers once it has it.
/// Windows reports each write from a thread of its own, which can be `late`: after the CLI's answer.
fn still_refused(late: bool, requests: &[(Request, &str)]) -> Vec<String> {
    let sandbox = Sandbox::for_cli("refused-acp", "antigravity");
    sandbox.write_config(&["acctA"]);
    let account = AccountId::new("acctA");
    for model in [NEON, HELIUM] {
        let refused = sandbox.store().refuse_model(&account, model, clock::now());
        refused.expect("a refusal");
    }
    let mut script = vec!["1 ok", "2 ok"];
    script.extend(requests.iter().map(|(_, answers)| *answers));
    sandbox.set_behavior("acctA", "scripted");
    sandbox.set_script("acctA", &[script.join("\n")]);

    let held = sandbox.root.join("held");
    let mut command = sandbox.wrapper(&[]);
    command.args(["agy", "acp"]);
    command.env("HARNESS_SWITCH_TEST_HELD_REPORT", &held);
    let mut host = Host::start(command);
    let opened = [load(CONVERSATION), load(OTHER)];
    let requests = opened
        .iter()
        .chain(requests.iter().map(|(request, _)| request));
    for (at, ((method, session, rest), answers)) in requests.zip(&script).enumerate() {
        let id = at + 1;
        if late {
            std::fs::write(&held, "").expect("hold the next report back");
        }
        host.send(&format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{{"sessionId":"{session}",{rest}}}}}"#
        ));
        for answer in answers.split(", ").filter(|answer| !answer.is_empty()) {
            let (id, _) = answer.split_once(' ').expect("an id and an answer");
            host.read_until(answer, |line| line.contains(&format!(r#""id":{id},"#)));
        }
        if late {
            std::fs::remove_file(&held).expect("let the report go on");
        }
    }
    let (lines, status) = host.finish();
    assert_eq!(status.code(), Some(0), "{lines:#?}");
    let refused = sandbox.usage_of("acctA").models.refused;
    refused.into_keys().collect()
}

#[test]
fn a_prompt_that_agy_acp_answers_ends_the_refusal_of_its_model_alone() {
    for (case, requests) in [
        (
            "its host set the model",
            vec![
                (set(CONVERSATION, NEON), "3 ok"),
                (prompt(CONVERSATION), "4 ended"),
            ],
        ),
        (
            "its host set it as an option, and then another option",
            vec![
                (option("model", NEON), "3 ok"),
                (option("mode", HELIUM), "4 ok"),
                (prompt(CONVERSATION), "5 ended"),
            ],
        ),
        (
            "the last model that the CLI took counts",
            vec![
                (set(CONVERSATION, HELIUM), "3 ok"),
                (set(CONVERSATION, NEON), "4 ok"),
                (set(CONVERSATION, HELIUM), "5 no such model"),
                (prompt(CONVERSATION), "6 ended"),
            ],
        ),
        (
            "each session has its own",
            vec![
                (set(CONVERSATION, NEON), "3 ok"),
                (set(OTHER, HELIUM), "4 ok"),
                (prompt(CONVERSATION), "5 ended"),
            ],
        ),
        (
            "a later prompt is answered",
            vec![
                (set(CONVERSATION, NEON), "3 ok"),
                (prompt(CONVERSATION), "4 cancelled"),
                (prompt(CONVERSATION), "5 overloaded"),
                (prompt(CONVERSATION), "6 ended"),
            ],
        ),
    ] {
        for late in [false, true] {
            assert_eq!(
                still_refused(late, &requests),
                [HELIUM],
                "{case}, late: {late}"
            );
        }
    }
}

#[test]
fn nothing_else_in_agy_acp_ends_a_refusal() {
    let chosen = || (set(CONVERSATION, NEON), "3 ok");
    for (case, requests) in [
        ("only the model was set", vec![chosen()]),
        (
            "on its default model",
            vec![(prompt(CONVERSATION), "3 ended")],
        ),
        (
            "the prompt was cancelled",
            vec![chosen(), (prompt(CONVERSATION), "4 cancelled")],
        ),
        (
            "the prompt failed",
            vec![chosen(), (prompt(CONVERSATION), "4 overloaded")],
        ),
        (
            "the CLI refused the model",
            vec![
                (set(CONVERSATION, NEON), "3 no such model"),
                (prompt(CONVERSATION), "4 ended"),
            ],
        ),
        (
            "another session's prompt",
            vec![chosen(), (prompt(OTHER), "4 ended")],
        ),
        (
            "the session was opened anew, on its default model",
            vec![
                chosen(),
                (load(CONVERSATION), "4 ok"),
                (prompt(CONVERSATION), "5 ended"),
            ],
        ),
        (
            "the model was set while the prompt ran",
            vec![
                (prompt(CONVERSATION), ""),
                (set(CONVERSATION, NEON), "4 ok, 3 ended"),
            ],
        ),
        (
            "another model was set while the prompt ran",
            vec![
                chosen(),
                (prompt(CONVERSATION), ""),
                (set(CONVERSATION, HELIUM), "5 ok, 4 ended"),
            ],
        ),
        (
            "the prompt did not wait for the model",
            vec![
                (set(CONVERSATION, NEON), ""),
                (prompt(CONVERSATION), "3 ok, 4 ended"),
            ],
        ),
    ] {
        assert_eq!(still_refused(false, &requests), [NEON, HELIUM], "{case}");
    }
}

/// The next account gets the model in its setup, which it accepts before it has answered a prompt on it.
#[test]
fn a_session_that_moves_ends_a_refusal_there_once_a_prompt_is_answered() {
    for (then, refused) in [("limited", true), ("ok", false)] {
        let plans = [("acctA", Some(LARGE)), ("acctB", Some(LARGE))];
        let sandbox = sandbox("refused-acp-move", "antigravity", &plans);
        run(&sandbox, &["agy", "-p", "hi"]);
        let long_ago = clock::now() - 3_700;
        for account in ["acctA", "acctB"] {
            let account = AccountId::new(account);
            let noted = sandbox.store().refuse_model(&account, NEON, long_ago);
            noted.expect("a refusal");
        }
        sandbox.set_behavior("acctA", "limited");
        sandbox.set_behavior("acctB", then);
        let mut host = acp(&sandbox);
        request(
            &mut host,
            2,
            "session/set_model",
            &set(CONVERSATION, NEON).2,
        );
        for id in [3, 4] {
            request(&mut host, id, "session/prompt", r#""prompt":[]"#);
        }
        host.finish();
        let got = sandbox.fake_note("acctB.stdin");
        assert_eq!(got.matches("session/set_model").count(), 1, "{got}");
        assert_eq!(got.matches("session/prompt").count(), 1, "{got}");
        let is_refused = |account: &str| {
            let models = sandbox.usage_of(account).models;
            models.refused_at(NEON).is_some()
        };
        assert_eq!(
            [is_refused("acctA"), is_refused("acctB")],
            [true, refused],
            "{then}"
        );
    }
}
