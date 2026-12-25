//! An existing chat returns to the account it last ran on, and leaves only when that account cannot serve it.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use harness_switch::clock;
use harness_switch::sessions::Sessions;
use harness_switch::usage::AccountId;

use crate::sandbox::{INITIALIZE, SESSION, Sandbox, user_message};

const HOUR: i64 = 3_600;
const DAY: i64 = 24 * HOUR;
/// A session no start has named before.
const NEW: &str = "1c9f7b63-4e8f-4b2a-9d35-7a2f0e8c6b41";

/// One way a CLI resumes a chat whose id its start names.
struct Resume {
    name: &'static str,
    cli: &'static str,
    args: &'static [&'static str],
    on_stdin: bool,
}

const CLAUDE_PRINT: Resume = Resume {
    name: "claude-print",
    cli: "claude",
    args: &["claude", "-p", "hi", "--resume"],
    on_stdin: false,
};

const CLAUDE_PRINT_JSON: Resume = Resume {
    name: "claude-print-json",
    cli: "claude",
    args: &[
        "claude",
        "-p",
        "hi",
        "--output-format",
        "stream-json",
        "--resume",
    ],
    on_stdin: false,
};

/// This one prints all its events in one array.
const CLAUDE_PRINT_JSON_ARRAY: Resume = Resume {
    name: "claude-print-json-array",
    cli: "claude",
    args: &[
        "claude",
        "-p",
        "hi",
        "--output-format",
        "json",
        "--verbose",
        "--resume",
    ],
    on_stdin: false,
};

/// It prints only a result.
const CLAUDE_PRINT_JSON_RESULT: Resume = Resume {
    name: "claude-print-json-result",
    cli: "claude",
    args: &["claude", "-p", "hi", "--output-format", "json", "--resume"],
    on_stdin: false,
};

const CLAUDE_INTERACTIVE: Resume = Resume {
    name: "claude-interactive",
    cli: "claude",
    args: &["claude", "--resume"],
    on_stdin: false,
};

const CLAUDE_STREAM: Resume = Resume {
    name: "claude-stream",
    cli: "claude",
    args: &[
        "claude",
        "--output-format",
        "stream-json",
        "--input-format",
        "stream-json",
        "--verbose",
        "--resume",
    ],
    on_stdin: true,
};

const ANTIGRAVITY_PRINT: Resume = Resume {
    name: "agy-print",
    cli: "antigravity",
    args: &[
        "agy",
        "-p",
        "hi",
        "--output-format",
        "json",
        "--conversation",
    ],
    on_stdin: false,
};

const ANTIGRAVITY_STREAM: Resume = Resume {
    name: "agy-stream",
    cli: "antigravity",
    args: &[
        "agy",
        "-p",
        "hi",
        "--output-format",
        "stream-json",
        "--conversation",
    ],
    on_stdin: false,
};

/// The wrapper only observes this one.
const ANTIGRAVITY_STREAM_BOTH: Resume = Resume {
    name: "agy-stream-both",
    cli: "antigravity",
    args: &[
        "agy",
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--conversation",
    ],
    on_stdin: false,
};

const ANTIGRAVITY_TEXT: Resume = Resume {
    name: "agy-text",
    cli: "antigravity",
    args: &["agy", "-p", "hi", "--conversation"],
    on_stdin: false,
};

const CODEX_EXEC_JSON: Resume = Resume {
    name: "codex-exec-json",
    cli: "codex",
    args: &["codex", "exec", "--json", "resume"],
    on_stdin: false,
};

const CODEX_EXEC: Resume = Resume {
    name: "codex-exec",
    cli: "codex",
    args: &["codex", "exec", "resume"],
    on_stdin: false,
};

const CODEX_INTERACTIVE: Resume = Resume {
    name: "codex-interactive",
    cli: "codex",
    args: &["codex", "resume"],
    on_stdin: false,
};

/// Added Antigravity accounts work on Linux only.
fn resumes() -> impl Iterator<Item = &'static Resume> {
    [
        &CLAUDE_PRINT,
        &CLAUDE_PRINT_JSON,
        &CLAUDE_PRINT_JSON_ARRAY,
        &CLAUDE_PRINT_JSON_RESULT,
        &CLAUDE_INTERACTIVE,
        &CLAUDE_STREAM,
        &CODEX_EXEC_JSON,
        &CODEX_EXEC,
        &CODEX_INTERACTIVE,
        &ANTIGRAVITY_TEXT,
        &ANTIGRAVITY_PRINT,
        &ANTIGRAVITY_STREAM,
        &ANTIGRAVITY_STREAM_BOTH,
    ]
    .into_iter()
    .filter(|resume| resume.cli != "antigravity" || cfg!(target_os = "linux"))
}

impl Resume {
    /// Whether the wrapper reads what the CLI prints. If not, it has only the exit code to go by.
    fn printed_as_json(&self) -> bool {
        self.args
            .iter()
            .any(|arg| *arg == "--json" || arg.ends_with("json"))
    }

    /// The ways its CLI fails without a sign-in, or for want of a network. The text output has them all as `failing`.
    fn sign_in_failures(&self) -> &'static [&'static str] {
        match self.cli {
            _ if !self.printed_as_json() => &[],
            "claude" => &["signed-out", "revoked", "unauthorized"],
            _ => &["signed-out", "revoked", "offline"],
        }
    }
}

struct Chat {
    resume: &'static Resume,
    sandbox: Sandbox,
}

impl Chat {
    /// A chat that last ran on `acctA` `idle` seconds ago. The strategy picks `acctB` for every new one.
    fn on_a(resume: &'static Resume, test: &str, idle: i64, options: &str) -> Self {
        let sandbox = Sandbox::for_cli(&format!("{test}-{}", resume.name), resume.cli);
        sandbox.write_config(&["acctA", "acctB"]);
        let config = std::fs::read_to_string(&sandbox.config).expect("config");
        let options = options.replace("CLI", resume.cli);
        sandbox.write_raw_config(&format!("{config}{options}\n"));
        let chat = Self { resume, sandbox };
        chat.uses("acctA", 0.5, 6 * DAY);
        chat.uses("acctB", 0.1, 2 * DAY);
        chat.last_ran_on("acctA", idle);
        chat
    }

    fn uses(&self, account: &str, used: f64, resets_in: i64) {
        let reset = clock::now() + resets_in;
        self.sandbox
            .seed(account, &[("seven_day", used, reset)], None);
    }

    fn sessions(&self) -> Sessions {
        Sessions::new(&self.sandbox.state, self.resume.cli)
    }

    fn last_ran_on(&self, account: &str, idle: i64) {
        self.sessions()
            .bind(SESSION, &AccountId::new(account), clock::now() - idle)
            .expect("bind");
    }

    fn home(&self) -> String {
        let binding = self.sessions().get(SESSION).expect("a home");
        binding.account.to_string()
    }

    fn command(&self, session: &str) -> Command {
        let mut command = self.sandbox.wrapper(&[]);
        command.args(self.resume.args).arg(session);
        command
    }

    fn begin(&self, session: &str) -> Child {
        for (_, note) in self.notes() {
            let _ = std::fs::remove_file(note);
        }
        let mut wrapper = self
            .command(session)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start wrapper");
        let mut stdin = wrapper.stdin.take().expect("stdin");
        if self.resume.on_stdin {
            let lines = format!("{}\n{}\n", INITIALIZE.trim_end(), user_message("hi"));
            // A CLI that fails at once reads none of it.
            let _ = stdin.write_all(lines.as_bytes());
        }
        wrapper
    }

    fn notes(&self) -> [(&'static str, PathBuf); 3] {
        ["acctA", "acctB", "acctC"]
            .map(|name| (name, self.sandbox.fake_dir.join(format!("{name}.ran"))))
    }

    /// The account a start with `session` runs on.
    fn start(&self, session: &str) -> String {
        let output = self.begin(session).wait_with_output().expect("output");
        let got = |note| std::fs::read_to_string(note).is_ok_and(|args| args.contains(session));
        let notes = self.notes();
        let ran: Vec<_> = notes.iter().filter(|(_, note)| got(note)).collect();
        assert_eq!(ran.len(), 1, "{}: {ran:?} {output:?}", self.resume.name);
        ran[0].0.to_owned()
    }

    /// The CLI that is `busy` on `acctB`.
    fn busy_on_b(&self) -> Option<i32> {
        self.sandbox.fake_note("acctB.pid").parse().ok()
    }

    fn resumes_on(&self) -> String {
        self.start(SESSION)
    }

    fn new_chat_starts_on(&self) -> String {
        self.start(NEW)
    }
}

#[test]
fn a_chat_returns_to_its_account_however_long_it_was_idle() {
    for resume in resumes() {
        for idle in [2 * HOUR, 5 * DAY, 29 * DAY] {
            let chat = Chat::on_a(resume, "home", idle, "");
            assert_eq!(chat.resumes_on(), "acctA", "{} {idle}", resume.name);
            assert_eq!(chat.new_chat_starts_on(), "acctB", "{}", resume.name);
        }
    }
}

#[test]
fn neither_priority_nor_a_cordon_nor_a_nearly_full_window_moves_an_idle_chat() {
    for resume in resumes() {
        let worse = "accounts.acctA = { priority = 5, cordon = true }";
        let chat = Chat::on_a(resume, "home-worse", 5 * HOUR, worse);
        chat.uses("acctA", 0.99, 6 * DAY);
        assert_eq!(chat.resumes_on(), "acctA", "{}", resume.name);
    }
}

#[test]
fn every_configured_sticky_seconds_gets_the_same_rule() {
    for resume in resumes() {
        for seconds in [0, 300, 3_600] {
            let options = format!("sticky_seconds = {seconds}");
            let chat = Chat::on_a(resume, "home-sticky", 5 * HOUR, &options);
            assert_eq!(chat.resumes_on(), "acctA", "{} {seconds}", resume.name);
        }
    }
}

#[test]
fn an_account_that_cannot_serve_an_idle_chat_releases_it_and_the_next_one_becomes_its_home() {
    let ended = "accounts.acctA = { ends_at = 2026-01-01 }";
    let ended_and_cordoned = "accounts.acctA = { ends_at = 2026-01-01, cordon = true }";
    for resume in resumes() {
        for (why, options, reason) in [
            ("blocked", "", "account-spent"),
            ("full", "", "account-spent"),
            ("disabled", "", "account-disabled"),
            ("signed-out", "", "account-signed-out"),
            ("ended", ended, "account-ended"),
            ("ended-cordoned", ended_and_cordoned, "account-ended"),
        ] {
            let chat = Chat::on_a(resume, &format!("home-{why}"), 5 * HOUR, options);
            let store = chat.sandbox.store();
            let a = AccountId::new("acctA");
            match why {
                "blocked" => {
                    let until = clock::now() + HOUR;
                    chat.sandbox.seed("acctA", &[], Some(until));
                }
                "full" => chat.uses("acctA", 1.0, 6 * DAY),
                "disabled" => assert!(!store.set_disabled_by_user(&a, true).expect("disable")),
                "signed-out" => sign_out(&chat, "acctA"),
                _ => {}
            }
            assert_eq!(chat.resumes_on(), "acctB", "{} {why}", resume.name);
            let log = chat.sandbox.decision_log();
            let moved = format!("pick account=acctB reason={reason} ");
            assert!(log.contains(&moved), "no `{moved}` in\n{log}");
            assert_eq!(chat.home(), "acctB", "{} {why}", resume.name);

            // The old account opens again and is now the strategy's choice.
            std::fs::remove_file(store.file(&a)).expect("forget the limit");
            chat.uses("acctA", 0.0, DAY);
            chat.last_ran_on("acctB", 5 * HOUR);
            assert_eq!(chat.resumes_on(), "acctB", "{} {why}", resume.name);
        }
    }
}

#[test]
fn a_resume_that_only_shows_a_limit_keeps_the_chats_home() {
    for resume in resumes() {
        for (first_to_open, options) in [
            ("acctA", ""),
            ("acctB", ""),
            ("acctA", "accounts.acctA = { cordon = true }"),
        ] {
            let chat = Chat::on_a(resume, "home-all-full", 5 * HOUR, options);
            let case = format!("{} {first_to_open} {options}", resume.name);
            // `acctB` frees up first. Set before every start, as the stand-in's own limit message names another reset.
            let all_full = || {
                chat.uses("acctA", 1.0, 6 * DAY);
                chat.uses("acctB", 1.0, HOUR);
            };
            for account in ["acctA", "acctB"] {
                chat.sandbox.set_behavior(account, "limited");
            }
            for _ in 0..2 {
                all_full();
                assert_eq!(chat.resumes_on(), "acctA", "{case}");
                assert_eq!(chat.home(), "acctA", "{case}");
            }
            all_full();
            assert_eq!(chat.new_chat_starts_on(), "acctB", "{case}");
            all_full();

            let store = chat.sandbox.store();
            let opened = store.file(&AccountId::new(first_to_open));
            std::fs::remove_file(opened).expect("forget the limit");
            chat.sandbox.set_behavior(first_to_open, "ok");
            assert_eq!(chat.resumes_on(), first_to_open, "{case}");
            assert_eq!(chat.home(), first_to_open, "{case}");
        }
    }
}

#[test]
fn starts_keep_a_months_chats_and_delete_older_ones_while_status_counts_the_active_ones() {
    let chat = Chat::on_a(&CLAUDE_PRINT, "home-kept", 29 * DAY, "");
    let id = |n: u32| format!("{n:08x}-0000-4000-8000-000000000000");
    let bind = |n: u32, idle: i64| {
        let at = clock::now() - idle;
        chat.sessions()
            .bind(&id(n), &AccountId::new("acctA"), at)
            .expect("bind");
    };
    bind(1, 31 * DAY);
    bind(2, 2 * HOUR);
    bind(3, HOUR / 2);
    let active = || {
        let output = chat
            .sandbox
            .wrapper(&[])
            .args(["status", "claude", "--json"])
            .output()
            .expect("status");
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).expect("json");
        report["clis"][0]["accounts"][0]["sessions"].clone()
    };
    assert_eq!(active(), 1, "seen within the hour");
    chat.new_chat_starts_on();
    assert_eq!(chat.sessions().get(&id(1)), None, "31 days old");
    for kept in [SESSION, &id(2), &id(3)] {
        assert!(chat.sessions().get(kept).is_some(), "{kept}");
    }
    assert_eq!(active(), 1);
}

/// `acctA` is out, so the next resume starts on `acctB`.
fn a_is_out(resume: &'static Resume, test: &str) -> Chat {
    let chat = Chat::on_a(resume, test, 5 * HOUR, "");
    chat.uses("acctA", 1.0, 6 * DAY);
    chat
}

fn sign_out(chat: &Chat, account: &str) {
    let store = chat.sandbox.store();
    let marked = store.sign_out(&AccountId::new(account), clock::now());
    assert!(marked.expect("sign out"));
}

/// `acctA` has room again. A new chat would still start on `acctB`.
fn a_reopens(chat: &Chat) {
    let a = AccountId::new("acctA");
    let store = chat.sandbox.store();
    std::fs::remove_file(store.file(&a)).expect("forget the limit");
    let _ = std::fs::remove_file(store.file(&AccountId::new("acctB")));
    chat.uses("acctA", 0.5, 6 * DAY);
    chat.uses("acctB", 0.1, 2 * DAY);
    let mut binding = chat.sessions().get(SESSION).expect("a home");
    binding.seen_at -= 5 * HOUR;
    let idle = clock::now() - binding.seen_at;
    chat.last_ran_on(binding.account.as_str(), idle);
}

#[test]
fn a_start_that_fails_on_another_account_leaves_the_chat_at_home() {
    for resume in resumes() {
        let mut failures = vec!["failing"];
        if resume.printed_as_json() {
            failures.extend(["limited", "silent"]);
        }
        failures.extend(resume.sign_in_failures());
        for failure in failures {
            for a_is in ["full", "signed-out"] {
                let case = format!("{} {failure}, acctA is {a_is}", resume.name);
                let chat = Chat::on_a(resume, &format!("home-{failure}"), 5 * HOUR, "");
                match a_is {
                    "full" => chat.uses("acctA", 1.0, 6 * DAY),
                    _ => sign_out(&chat, "acctA"),
                }
                chat.sandbox.set_behavior("acctB", failure);
                for _ in 0..2 {
                    let b = chat.sandbox.store().file(&AccountId::new("acctB"));
                    let _ = std::fs::remove_file(b);
                    chat.uses("acctB", 0.1, 2 * DAY);
                    assert_eq!(chat.resumes_on(), "acctB", "{case}");
                    assert_eq!(chat.home(), "acctA", "{case}");
                }

                a_reopens(&chat);
                assert_eq!(chat.resumes_on(), "acctA", "{case}");
                assert_eq!(chat.home(), "acctA", "{case}");
            }
        }
    }
}

/// Nothing but a sign-in brings `acctA` back, and `acctB` is full. A start on either only shows a message.
#[test]
fn a_chat_whose_home_is_signed_out_starts_there_until_another_account_answers() {
    for resume in resumes() {
        let chat = Chat::on_a(resume, "home-signed-out", 5 * HOUR, "");
        sign_out(&chat, "acctA");
        chat.sandbox.set_behavior("acctA", "signed-out");
        chat.sandbox.set_behavior("acctB", "limited");
        for _ in 0..2 {
            chat.uses("acctB", 1.0, HOUR);
            assert_eq!(chat.resumes_on(), "acctA", "{}", resume.name);
            assert_eq!(chat.home(), "acctA", "{}", resume.name);
        }
        let log = chat.sandbox.decision_log();
        let why = |line: &str| {
            line.contains("pick account=acctA reason=account-signed-out ")
                && line.contains(" signed-out-since=")
        };
        assert_eq!(log.lines().filter(|line| why(line)).count(), 2, "{log}");
        chat.uses("acctB", 1.0, HOUR);
        assert_eq!(chat.new_chat_starts_on(), "acctB", "{}", resume.name);

        let store = chat.sandbox.store();
        std::fs::remove_file(store.file(&AccountId::new("acctB"))).expect("forget the limit");
        chat.uses("acctB", 0.1, 2 * DAY);
        chat.sandbox.set_behavior("acctB", "ok");
        assert_eq!(chat.resumes_on(), "acctB", "{}", resume.name);
        assert_eq!(chat.home(), "acctB", "{}", resume.name);
    }
}

/// At 95 percent an account takes no new session while another one has room. A chat that lives there goes on.
#[test]
fn a_chat_idle_for_over_an_hour_returns_to_an_account_at_95_percent() {
    for resume in resumes() {
        let chat = Chat::on_a(resume, "home-95", HOUR + 60, "");
        let a_and_b_have_room = || {
            for account in ["acctA", "acctB"] {
                let file = chat.sandbox.store().file(&AccountId::new(account));
                let _ = std::fs::remove_file(file);
            }
            // `acctA` would come first by its deadline.
            let (soon, later) = (clock::now() + 4 * HOUR, clock::now() + DAY);
            let windows = [("five_hour", 0.95, soon), ("seven_day", 0.95, later)];
            chat.sandbox.seed("acctA", &windows, None);
            chat.uses("acctB", 0.1, 2 * DAY);
        };
        let resumes_after_over_an_hour = || {
            chat.last_ran_on(&chat.home(), HOUR + 60);
            chat.resumes_on()
        };
        a_and_b_have_room();
        assert_eq!(chat.new_chat_starts_on(), "acctB", "{}", resume.name);
        assert_eq!(resumes_after_over_an_hour(), "acctA", "{}", resume.name);

        chat.uses("acctA", 1.0, 6 * DAY);
        chat.sandbox.set_behavior("acctB", "failing");
        assert_eq!(resumes_after_over_an_hour(), "acctB", "{}", resume.name);
        chat.sandbox.set_behavior("acctB", "ok");
        a_and_b_have_room();
        assert_eq!(resumes_after_over_an_hour(), "acctA", "{}", resume.name);

        chat.uses("acctA", 1.0, 6 * DAY);
        assert_eq!(resumes_after_over_an_hour(), "acctB", "{}", resume.name);
        a_and_b_have_room();
        assert_eq!(resumes_after_over_an_hour(), "acctB", "{}", resume.name);
    }
}

/// Of the CLIs whose start names the chat, only Claude Code's stream can move while it runs.
#[test]
fn a_chat_that_has_to_move_while_it_runs_changes_its_home_once_the_next_account_answers() {
    for leaves in ["limited", "signed-out", "revoked"] {
        for (next, home) in [
            ("ok", "acctB"),
            ("limited", "acctA"),
            ("signed-out", "acctA"),
            ("revoked", "acctA"),
            ("unauthorized", "acctA"),
            ("failing", "acctA"),
            ("silent", "acctA"),
        ] {
            let case = format!("{leaves}, then {next}");
            let chat = Chat::on_a(&CLAUDE_STREAM, "home-in-run", 5 * HOUR, "");
            chat.sandbox.set_behavior("acctA", leaves);
            chat.sandbox.set_behavior("acctB", next);
            let output = chat.begin(SESSION).wait_with_output().expect("output");
            let ran = chat.notes().map(|(_, note)| note.exists());
            assert_eq!(ran, [true, true, false], "{case}: {output:?}");
            assert_eq!(chat.home(), home, "{case}");

            chat.sandbox.set_behavior("acctA", "ok");
            chat.sandbox.set_behavior("acctB", "ok");
            a_reopens(&chat);
            assert_eq!(chat.resumes_on(), home, "{case}");
        }
    }
}

/// Claude Code 2.1.357 ran `/cost` for this without a sign-in or a network. Older versions print the type first.
#[test]
fn a_local_command_on_another_account_leaves_the_chat_at_home_and_an_answer_moves_it() {
    let printed = include_str!("../fixtures/claude_local_command.jsonl");
    let type_first = printed.replace(r#""type":"result","#, "").replace(
        r#"{"is_error":false"#,
        r#"{"type":"result","is_error":false"#,
    );
    assert_ne!(type_first, printed);
    for lines in [printed, &type_first] {
        let chat = a_is_out(&CLAUDE_STREAM, "home-local-command");
        let lines: Vec<_> = lines.lines().map(str::to_owned).collect();
        chat.sandbox.set_script("acctB", &lines);
        assert_eq!(chat.resumes_on(), "acctB");
        assert_eq!(chat.home(), "acctA");
        std::fs::remove_file(chat.sandbox.fake_dir.join("acctB.script")).expect("script");
        assert_eq!(chat.resumes_on(), "acctB");
        assert_eq!(chat.home(), "acctB");
    }
}

#[test]
fn a_cli_that_cannot_be_started_moves_no_chat_and_records_no_new_one() {
    for resume in resumes() {
        let chat = a_is_out(resume, "home-no-binary");
        let config = std::fs::read_to_string(&chat.sandbox.config).expect("config");
        let missing = config.replace("hs-fake-cli", "hs-no-such-cli");
        assert_ne!(missing, config);
        chat.sandbox.write_raw_config(&missing);
        for session in [SESSION, NEW] {
            let output = chat.begin(session).wait_with_output().expect("output");
            assert!(!output.status.success(), "{}", resume.name);
        }
        assert_eq!(chat.home(), "acctA", "{}", resume.name);
        assert_eq!(chat.sessions().get(NEW), None, "{}", resume.name);

        chat.sandbox.write_raw_config(&config);
        a_reopens(&chat);
        assert_eq!(chat.resumes_on(), "acctA", "{}", resume.name);
    }
}

#[test]
fn a_start_that_ends_later_does_not_undo_the_move_of_another_one() {
    for resume in resumes() {
        for ends in ["ok", "failing"] {
            let case = format!("{} {ends}", resume.name);
            let chat = Chat::on_a(resume, &format!("home-race-{ends}"), 5 * HOUR, "");
            chat.sandbox.write_config(&["acctA", "acctB", "acctC"]);
            chat.uses("acctA", 1.0, 6 * DAY);
            chat.uses("acctC", 0.1, 5 * DAY);
            chat.sandbox.set_behavior("acctB", "busy");
            let slow = chat.begin(SESSION);
            wait_until(&case, || chat.busy_on_b().is_some());
            assert_eq!(
                chat.home(),
                "acctA",
                "{case}: nothing has worked on acctB yet"
            );

            chat.uses("acctB", 1.0, 2 * DAY);
            assert_eq!(chat.resumes_on(), "acctC", "{case}");
            assert_eq!(chat.home(), "acctC", "{case}");

            chat.sandbox.set_behavior("acctB", ends);
            let ended = slow.wait_with_output().expect("output").status;
            let code = if ends == "ok" { 0 } else { 3 };
            assert_eq!(ended.code(), Some(code), "{case}");
            assert_eq!(chat.home(), "acctC", "{case}");
        }
    }
}

/// All of it takes less than a second, so the times in the chat's file are often the same.
#[test]
fn a_start_that_ends_later_does_not_take_a_chat_that_came_back_to_its_account() {
    for resume in resumes() {
        for (between, ends, home) in [
            (&["acctC", "acctA"][..], "ok", "acctA"),
            (&["acctC", "acctA"], "failing", "acctA"),
            (&["acctA"], "ok", "acctB"),
            (&["acctA"], "failing", "acctA"),
        ] {
            let case = format!("{} {between:?} {ends}", resume.name);
            let chat = Chat::on_a(resume, "home-came-back", 5 * HOUR, "");
            chat.sandbox.write_config(&["acctA", "acctB", "acctC"]);
            chat.uses("acctA", 1.0, 6 * DAY);
            chat.uses("acctC", 0.1, 5 * DAY);
            chat.sandbox.set_behavior("acctB", "busy");
            let slow = chat.begin(SESSION);
            wait_until(&case, || chat.busy_on_b().is_some());

            for &next in between {
                for account in ["acctA", "acctB", "acctC"] {
                    let used = if account == next { 0.1 } else { 1.0 };
                    chat.uses(account, used, 5 * DAY);
                }
                assert_eq!(chat.resumes_on(), next, "{case}");
                assert_eq!(chat.home(), next, "{case}");
            }

            chat.sandbox.set_behavior("acctB", ends);
            let ended = slow.wait_with_output().expect("output").status;
            let code = if ends == "ok" { 0 } else { 3 };
            assert_eq!(ended.code(), Some(code), "{case}");
            for account in ["acctA", "acctB", "acctC"] {
                chat.uses(account, 0.1, 5 * DAY);
            }
            chat.sandbox.set_behavior("acctB", "ok");
            assert_eq!(chat.resumes_on(), home, "{case}");
        }
    }
}

pub fn wait_until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn plain_resumes() -> impl Iterator<Item = &'static Resume> {
    resumes().filter(|resume| !resume.printed_as_json())
}

/// The wrapper stays for a start away from home, and gives up its place to the CLI for one at home. Nobody can tell.
#[test]
fn a_plain_start_away_from_home_keeps_the_bytes_and_the_exit_code() {
    for resume in plain_resumes() {
        for code in ["0", "7"] {
            let run = |chat: &Chat| {
                let mut command = chat.command(SESSION);
                command.env("FAKE_EXIT", code).stderr(Stdio::piped());
                command.output().expect("run wrapper")
            };
            let at_home = run(&Chat::on_a(resume, "home-bytes", HOUR, ""));
            let chat = a_is_out(resume, "home-bytes-away");
            let away = run(&chat);
            let case = format!("{} {code}", resume.name);
            assert_eq!(at_home.stdout, b"acct=acctA\nraw\x00\xff\n", "{case}");
            assert_eq!(away.stdout, b"acct=acctB\nraw\x00\xff\n", "{case}");
            assert_eq!(away.stderr, at_home.stderr, "{case}");
            assert_eq!(away.status, at_home.status, "{case}");
            assert_eq!(away.status.code(), code.parse().ok(), "{case}");
            let home = if code == "0" { "acctB" } else { "acctA" };
            assert_eq!(chat.home(), home, "{case}");
        }
    }
}

/// A host that knows only the wrapper's process signals that one, and reads how it ended.
#[cfg(unix)]
#[test]
fn a_plain_start_away_from_home_gets_the_signals_and_ends_by_them() {
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    let signals = [
        Signal::SIGINT,
        Signal::SIGTERM,
        Signal::SIGHUP,
        Signal::SIGUSR1,
    ];
    for resume in plain_resumes() {
        for signal in signals {
            let case = format!("{} {signal}", resume.name);
            let chat = a_is_out(resume, "home-signals");
            chat.sandbox.set_behavior("acctB", "busy");
            // Even from a terminal, its Ctrl-C would not reach this group.
            let mut run = chat.command(SESSION).process_group(0).spawn().expect("run");
            wait_until(&case, || chat.busy_on_b().is_some());
            let wrapper = Pid::from_raw(i32::try_from(run.id()).expect("pid"));
            kill(wrapper, signal).expect("signal the wrapper");
            let status = run.wait().expect("wait");
            assert_eq!(status.signal(), Some(signal as i32), "{case} {status}");
            assert_eq!(chat.home(), "acctA", "{case}");
        }
    }
}

/// `nohup`, and a script for what it runs in the background, start a program with signals ignored that would end it. An `exec`
/// keeps that, a handler does not.
#[cfg(unix)]
#[test]
fn a_plain_start_away_from_home_ignores_the_signals_that_its_caller_ignores() {
    use nix::sys::signal::{Signal, kill, killpg};
    use nix::unistd::Pid;
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    let start = |chat: &Chat, ignored: &str| {
        let script = format!("trap '' {ignored}; exec \"$0\" \"$@\"");
        let caller = ["/bin/sh", "-c", script.as_str()].map(Into::into);
        let mut command = chat.sandbox.wrapper(&caller);
        command.args(chat.resume.args).arg(SESSION);
        command.process_group(0).stdout(Stdio::piped());
        let run = command.spawn().expect("run");
        let wrapper = Pid::from_raw(i32::try_from(run.id()).expect("pid"));
        (run, wrapper)
    };
    for resume in plain_resumes() {
        let name = resume.name;
        let chat = a_is_out(resume, "home-ignored");
        chat.sandbox.set_behavior("acctB", "busy");
        let (run, wrapper) = start(&chat, "HUP INT QUIT TERM USR1 USR2");
        wait_until(name, || chat.busy_on_b().is_some());
        for signal in [
            Signal::SIGHUP,
            Signal::SIGINT,
            Signal::SIGQUIT,
            Signal::SIGTERM,
            Signal::SIGUSR1,
            Signal::SIGUSR2,
        ] {
            killpg(wrapper, signal).expect("signal the group");
        }
        std::thread::sleep(Duration::from_millis(60));
        chat.sandbox.set_behavior("acctB", "ok");
        let output = run.wait_with_output().expect("output");
        assert!(output.status.success(), "{name} {}", output.status);
        assert_eq!(output.stdout, b"acct=acctB\nraw\x00\xff\n", "{name}");
        assert_eq!(chat.home(), "acctB", "{name}");

        // One that the caller does not ignore still ends it.
        let chat = a_is_out(resume, "home-ignored-one");
        chat.sandbox.set_behavior("acctB", "busy");
        let (mut run, wrapper) = start(&chat, "HUP");
        wait_until(name, || chat.busy_on_b().is_some());
        kill(wrapper, Signal::SIGHUP).expect("signal the wrapper");
        kill(wrapper, Signal::SIGTERM).expect("signal the wrapper");
        let status = run.wait().expect("wait");
        assert_eq!(status.signal(), Some(Signal::SIGTERM as i32), "{name}");
        assert_eq!(chat.home(), "acctA", "{name}");
    }

    // A CLI may handle what its caller ignored, as Claude Code does with SIGINT. So the wrapper still passes that on.
    let chat = a_is_out(&CODEX_EXEC, "home-ignored-handled");
    chat.sandbox.set_behavior("acctB", "counting");
    let (mut run, wrapper) = start(&chat, "INT");
    let interrupts = || chat.sandbox.signals_of("acctB").get(1).copied();
    wait_until("the CLI", || interrupts().is_some());
    // This CLI is ready at once, which can be before the wrapper is.
    wait_until("the first one", || {
        kill(wrapper, Signal::SIGINT).expect("signal the wrapper");
        std::thread::sleep(Duration::from_millis(100));
        interrupts() >= Some(1)
    });
    std::thread::sleep(Duration::from_millis(150));
    let before = interrupts().expect("count");
    kill(wrapper, Signal::SIGINT).expect("signal the wrapper");
    wait_until("one more", || interrupts() == Some(before + 1));
    killpg(wrapper, Signal::SIGINT).expect("signal the group");
    wait_until("one more", || interrupts() == Some(before + 2));
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(interrupts(), Some(before + 2));
    chat.sandbox.set_behavior("acctB", "ok");
    assert!(run.wait().expect("wait").success());
}

/// A script knows only the process that it started, and a terminal or `kill 0` signals the whole group. In the wrapper's place
/// the CLI would get each signal once, either way.
#[cfg(unix)]
fn gets_each_signal_once(chat: &Chat, wrapper: nix::unistd::Pid, case: &str) {
    use nix::sys::signal::{Signal, kill, killpg};
    let signals = [
        Signal::SIGHUP,
        Signal::SIGINT,
        Signal::SIGQUIT,
        Signal::SIGTERM,
        Signal::SIGUSR1,
        Signal::SIGUSR2,
    ];
    let before = chat.sandbox.signals_of("acctB");
    let mut expected = before.clone();
    for whom in ["wrapper", "group", "wrapper"] {
        for (index, signal) in signals.into_iter().enumerate() {
            let sent = if whom == "group" {
                killpg(wrapper, signal)
            } else {
                kill(wrapper, signal)
            };
            sent.expect("signal");
            expected[index] += 1;
            wait_until(&format!("{case} {signal} for the {whom}"), || {
                chat.sandbox.signals_of("acctB") == expected
            });
        }
        // A second one would be there by then.
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(chat.sandbox.signals_of("acctB"), expected, "{case} {whom}");
    }
}

#[cfg(unix)]
#[test]
fn a_plain_start_away_from_home_gets_each_signal_once_and_leaves_no_process() {
    use nix::errno::Errno;
    use nix::sys::signal::{Signal, kill, killpg};
    use nix::unistd::Pid;
    use std::os::unix::process::CommandExt;
    for resume in plain_resumes() {
        let name = resume.name;
        for killed in [false, true] {
            let chat = a_is_out(resume, "home-each-once");
            chat.sandbox.set_behavior("acctB", "counting");
            let mut run = chat.command(SESSION).process_group(0).spawn().expect("run");
            wait_until(name, || chat.sandbox.signals_of("acctB").len() == 6);
            let wrapper = Pid::from_raw(i32::try_from(run.id()).expect("pid"));
            if killed {
                kill(wrapper, Signal::SIGKILL).expect("kill the wrapper");
                run.wait().expect("wait");
                chat.sandbox.set_behavior("acctB", "ok");
            } else {
                gets_each_signal_once(&chat, wrapper, name);
                chat.sandbox.set_behavior("acctB", "ok");
                assert!(run.wait().expect("wait").success(), "{name}");
                assert_eq!(chat.home(), "acctB", "{name}");
                assert_eq!(killpg(wrapper, None), Err(Errno::ESRCH), "{name}");
            }
            wait_until(name, || killpg(wrapper, None) == Err(Errno::ESRCH));
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_plain_start_at_a_terminal_gets_each_key_and_each_signal_once() {
    use nix::unistd::{Pid, getpgid};
    for resume in plain_resumes() {
        let name = resume.name;
        let chat = a_is_out(resume, "home-each-key-once");
        chat.sandbox.set_behavior("acctB", "counting");
        let args = [resume.args, &[SESSION]].concat();
        let mut terminal = chat
            .sandbox
            .wrapper_at_a_terminal(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .expect("run");
        let counts = || chat.sandbox.signals_of("acctB");
        wait_until(name, || counts().len() == 6);
        let mut keys = terminal.stdin.take().expect("keys");
        for (key, expected) in [(b"\x03", [0, 1, 0, 0, 0, 0]), (b"\x1c", [0, 1, 1, 0, 0, 0])] {
            keys.write_all(key).expect("key");
            wait_until(&format!("{name} {key:?}"), || counts() == expected);
            std::thread::sleep(Duration::from_millis(150));
            assert_eq!(counts(), expected, "{name} {key:?}");
        }
        // The wrapper leads the terminal's foreground group.
        let cli = chat.busy_on_b().map(Pid::from_raw);
        gets_each_signal_once(&chat, getpgid(cli).expect("group"), name);
        chat.sandbox.set_behavior("acctB", "ok");
        assert!(terminal.wait().expect("wait").success(), "{name}");
        assert_eq!(chat.home(), "acctB", "{name}");
    }
}

/// Between its handlers and the CLI's first moment, a signal comes to the wrapper only, also one for the group. In the
/// wrapper's place it would end the start.
#[cfg(target_os = "linux")]
#[test]
fn a_signal_right_before_the_cli_runs_is_not_lost() {
    use nix::sys::signal::{Signal, kill, killpg};
    use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
    use nix::unistd::Pid;
    use std::os::unix::process::CommandExt;
    let handles = |pid: Pid, signal: Signal| {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
        let mask = status.lines().find_map(|line| line.strip_prefix("SigCgt:"));
        let mask = mask.and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok());
        mask.is_some_and(|mask| mask >> (signal as i32 - 1) & 1 == 1)
    };
    for signal in [Signal::SIGINT, Signal::SIGTERM] {
        for whom in ["group", "wrapper"] {
            for _ in 0..12 {
                let chat = a_is_out(&CODEX_EXEC, "home-early-signal");
                chat.sandbox.set_behavior("acctB", "busy");
                let mut run = chat.command(SESSION).process_group(0).spawn().expect("run");
                let wrapper = Pid::from_raw(i32::try_from(run.id()).expect("pid"));
                let started = Instant::now();
                while !handles(wrapper, Signal::SIGUSR2) {
                    assert!(started.elapsed() < Duration::from_secs(20), "no handler");
                }
                let send = if whom == "group" { killpg } else { kill };
                send(wrapper, signal).expect("signal");
                let ended = WaitStatus::Signaled(wrapper, signal, false);
                let news = || waitpid(wrapper, Some(WaitPidFlag::WNOHANG));
                wait_until(&format!("{signal} for the {whom}"), || news() == Ok(ended));
                let _ = run.wait();
                assert_eq!(chat.home(), "acctA", "{signal} for the {whom}");
            }
        }
    }
}

/// `kill -TSTP` on the start stopped the CLI when that was in the wrapper's place. SIGCONT is for the one it went to too.
#[cfg(unix)]
#[test]
fn a_stop_for_the_wrapper_alone_stops_the_cli_too() {
    use nix::sys::signal::{Signal, kill, killpg};
    use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
    use nix::unistd::Pid;
    use std::os::unix::process::CommandExt;
    for resume in plain_resumes() {
        let chat = a_is_out(resume, "home-stop-alone");
        chat.sandbox.set_behavior("acctB", "busy");
        let mut run = chat.command(SESSION).process_group(0).spawn().expect("run");
        wait_until(resume.name, || chat.busy_on_b().is_some());
        // A stop that comes before the wrapper is ready stops it without the CLI.
        std::thread::sleep(Duration::from_millis(100));
        let wrapper = Pid::from_raw(i32::try_from(run.id()).expect("pid"));
        let news = || waitpid(wrapper, Some(WaitPidFlag::WUNTRACED | WaitPidFlag::WNOHANG));
        for round in 0..8 {
            let case = format!("{} {round}", resume.name);
            let send = if round % 3 == 1 { killpg } else { kill };
            send(wrapper, Signal::SIGTSTP).expect("stop");
            let stopped = WaitStatus::Stopped(wrapper, Signal::SIGTSTP);
            // It stops only once the CLI has.
            wait_until(&case, || news() == Ok(stopped));
            send(wrapper, Signal::SIGCONT).expect("go on");
            std::thread::sleep(Duration::from_millis(80));
            assert_eq!(news(), Ok(WaitStatus::StillAlive), "{case}");
        }
        chat.sandbox.set_behavior("acctB", "ok");
        assert!(run.wait().expect("wait").success(), "{}", resume.name);
        assert_eq!(chat.home(), "acctB", "{}", resume.name);
    }
}

/// The stop of a CLI is old news once somebody has let the group go on. A wrapper that stops for it then leaves the shell and
/// the running CLI both reading the terminal.
#[cfg(unix)]
#[test]
fn a_plain_start_away_from_home_stops_and_goes_on_with_its_group_each_time() {
    use nix::sys::signal::{Signal, killpg};
    use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
    use nix::unistd::Pid;
    use std::os::unix::process::CommandExt;
    for resume in [&CLAUDE_INTERACTIVE, &CODEX_EXEC] {
        for signal in [Signal::SIGTSTP, Signal::SIGSTOP] {
            let case = format!("{} {signal}", resume.name);
            let chat = a_is_out(resume, "home-group-stop");
            chat.sandbox.set_behavior("acctB", "busy");
            let mut run = chat.command(SESSION).process_group(0).spawn().expect("run");
            wait_until(&case, || chat.busy_on_b().is_some());
            let wrapper = Pid::from_raw(i32::try_from(run.id()).expect("pid"));
            for round in 0..30 {
                killpg(wrapper, signal).expect("stop the group");
                let seen = waitpid(wrapper, Some(WaitPidFlag::WUNTRACED)).expect("wait");
                assert_eq!(seen, WaitStatus::Stopped(wrapper, signal), "{case} {round}");
                // Both are down now, as when a person comes back to it.
                std::thread::sleep(Duration::from_millis(2));
                killpg(wrapper, Signal::SIGCONT).expect("go on");
                std::thread::sleep(Duration::from_millis(5));
                let news = WaitPidFlag::WUNTRACED | WaitPidFlag::WNOHANG;
                let seen = waitpid(wrapper, Some(news)).expect("wait");
                assert_eq!(seen, WaitStatus::StillAlive, "{case} {round}");
            }
            assert_eq!(chat.home(), "acctA", "{case}");
            chat.sandbox.set_behavior("acctB", "ok");
            assert!(run.wait().expect("wait").success(), "{case}");
            assert_eq!(chat.home(), "acctB", "{case}");
        }
    }
}

/// Linux forgets that a CLI went on once that CLI begins to end. A wrapper that takes the silence for a CLI that is still
/// stopped stops for one that is gone.
#[cfg(target_os = "linux")]
#[test]
fn a_cli_that_ends_right_after_a_stop_does_not_stop_its_wrapper() {
    use nix::sys::signal::{Signal, kill};
    use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
    use nix::unistd::Pid;
    let mut trials = 0;
    for step in 0..40 {
        let chat = a_is_out(&CLAUDE_INTERACTIVE, "home-ends-late");
        chat.sandbox.set_behavior("acctB", "busy");
        let mut run = chat.command(SESSION).spawn().expect("run");
        wait_until("busy", || chat.busy_on_b().is_some());
        let cli = chat.busy_on_b().expect("pid");
        std::thread::sleep(Duration::from_millis(20));
        let stopped = Instant::now();
        kill(Pid::from_raw(cli), Signal::SIGSTOP).expect("stop the CLI");
        std::thread::sleep(Duration::from_millis(2));
        kill(Pid::from_raw(cli), Signal::SIGCONT).expect("let it go on");
        // The wrapper stops for a CLI that is stopped for longer than this.
        let in_time = stopped.elapsed() < Duration::from_millis(15);
        // The wrapper looks again about 20 ms after the stop.
        while stopped.elapsed() < Duration::from_micros(19_000 + 50 * step) {}
        kill(Pid::from_raw(cli), Signal::SIGKILL).expect("end the CLI");
        let wrapper = Pid::from_raw(i32::try_from(run.id()).expect("pid"));
        let seen = waitpid(wrapper, Some(WaitPidFlag::WUNTRACED)).expect("wait");
        if matches!(seen, WaitStatus::Stopped(..)) {
            run.kill().expect("end the wrapper");
        }
        // Fails for a wrapper that has ended, because `waitpid` has seen that already.
        let _ = run.wait();
        let ended = WaitStatus::Signaled(wrapper, Signal::SIGKILL, false);
        assert!(seen == ended || !in_time, "{step}: {seen:?}");
        trials += u8::from(in_time);
    }
    assert!(trials > 0, "this machine is too slow to tell");
}

/// A shell at a terminal, and what its screen shows.
#[cfg(target_os = "linux")]
struct Shell {
    script: Child,
    keys: std::process::ChildStdin,
    screen: std::sync::Arc<std::sync::Mutex<String>>,
}

#[cfg(target_os = "linux")]
impl Shell {
    fn open(chat: &Chat) -> Self {
        use std::io::Read;
        let mut command = Command::new("/usr/bin/script");
        chat.sandbox.configure(&mut command);
        let mut script = command
            .env("SHELL", "/bin/sh")
            .env("PS1", "> ")
            .args(["-qec", "exec /bin/bash --norc --noprofile --noediting -i"])
            .arg("/dev/null")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("open a shell");
        let mut output = script.stdout.take().expect("stdout");
        let screen = std::sync::Arc::<std::sync::Mutex<String>>::default();
        let shown = std::sync::Arc::clone(&screen);
        std::thread::spawn(move || {
            let mut bytes = [0; 4096];
            while let Ok(read @ 1..) = output.read(&mut bytes) {
                let text = String::from_utf8_lossy(&bytes[..read]);
                shown.lock().expect("screen").push_str(&text);
            }
        });
        let keys = script.stdin.take().expect("stdin");
        Self {
            script,
            keys,
            screen,
        }
    }

    fn types(&mut self, keys: &str) {
        self.keys.write_all(keys.as_bytes()).expect("type");
    }

    fn times(&self, text: &str) -> usize {
        self.screen.lock().expect("screen").matches(text).count()
    }

    fn waits_for(&self, text: &str, times: usize) {
        let what = || format!("{text} {times}: {}", self.screen.lock().expect("screen"));
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.times(text) < times {
            assert!(Instant::now() < deadline, "{}", what());
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Resumes the chat, whose next account is `acctB`.
    fn resumes(&mut self, chat: &Chat, tail: &str) {
        chat.sandbox.set_behavior("acctB", "typing");
        let wrapper = crate::sandbox::wrapper_exe();
        let args = [chat.resume.args, &[SESSION]].concat().join(" ");
        self.types(&format!("'{}' {args}{tail}\n", wrapper.display()));
        self.waits_for("acctB reads", 1);
    }
}

#[cfg(target_os = "linux")]
impl Drop for Shell {
    fn drop(&mut self) {
        let _ = self.script.kill();
        let _ = self.script.wait();
    }
}

/// Every line goes to the one that the screen shows: to the shell while the CLI is stopped, and after one `fg` to the CLI.
#[cfg(target_os = "linux")]
#[test]
fn one_fg_brings_a_stopped_cli_back_however_it_was_stopped() {
    const ROUNDS: usize = 15;
    for resume in [&CLAUDE_INTERACTIVE, &CODEX_INTERACTIVE] {
        for (stop, status, ends, home) in [
            ("\x1a", 148, 4, "acctA"),
            ("stop-group\n", 148, 0, "acctB"),
            ("stop-group-hard\n", 147, 4, "acctA"),
            ("stop-self\n", 147, 0, "acctB"),
        ] {
            let chat = a_is_out(resume, "home-fg");
            let mut shell = Shell::open(&chat);
            shell.resumes(&chat, "");
            let cli = chat.busy_on_b().expect("pid");
            for round in 1..=ROUNDS {
                shell.types(stop);
                shell.waits_for("Stopped", round);
                // The shell tells what became of the wrapper. The CLI stops at the same signal, but not at the same instant.
                wait_until(stop, || is_stopped(cli));
                shell.types(&format!("echo shell-$?-$((100+{round}))\n"));
                shell.waits_for(&format!("shell-{status}-{}", 100 + round), 1);
                shell.types(&format!("fg\nline-{round}\n"));
                shell.waits_for(&format!("acctB got line-{round}\r"), 1);
            }
            assert_eq!(shell.times("Stopped"), ROUNDS, "{} {stop:?}", resume.name);
            assert_eq!(shell.times("not found"), 0, "{} {stop:?}", resume.name);
            shell.types(&format!("quit {ends}\necho end-$?\n"));
            shell.waits_for(&format!("end-{ends}"), 1);
            assert_eq!(chat.home(), home, "{} {stop:?}", resume.name);
        }
    }
}

/// No program can hold a SIGSTOP. The shell has its prompt back then, and a CLI that still waits in `read` would take the
/// next command.
#[cfg(target_os = "linux")]
#[test]
fn a_command_typed_after_a_stop_of_the_wrapper_alone_goes_to_the_shell() {
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::{Pid, getpgid};
    for resume in [&CLAUDE_INTERACTIVE, &CODEX_INTERACTIVE] {
        let name = resume.name;
        let chat = a_is_out(resume, "home-shell-input");
        let mut shell = Shell::open(&chat);
        shell.resumes(&chat, "");
        wrapper_is_ready(&chat);
        let cli = chat.busy_on_b().expect("pid");
        // The wrapper leads the terminal's foreground group.
        let wrapper = getpgid(Some(Pid::from_raw(cli))).expect("group");
        for round in 1..=5 {
            kill(wrapper, Signal::SIGSTOP).expect("stop the wrapper");
            shell.waits_for("Stopped", round);
            // Nobody types faster than this.
            std::thread::sleep(Duration::from_millis(200));
            shell.types(&format!("echo shell-$((100+{round}))\n"));
            shell.waits_for(&format!("shell-{}", 100 + round), 1);
            assert!(is_stopped(cli), "{name} {round}");
            shell.types(&format!("fg\nline-{round}\n"));
            shell.waits_for(&format!("acctB got line-{round}\r"), 1);
        }
        assert_eq!(shell.times("acctB got echo"), 0, "{name}");
        shell.types("quit 0\necho end-$?\n");
        shell.waits_for("end-0", 1);
        assert_eq!(chat.home(), "acctB", "{name}");
    }
}

/// Somebody who stops or continues one of the two means the run.
#[cfg(target_os = "linux")]
#[test]
fn the_wrapper_and_the_cli_stop_and_go_on_together_whichever_of_them_was_told() {
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;
    use std::os::unix::process::CommandExt;
    for resume in plain_resumes() {
        let chat = a_is_out(resume, "home-together");
        chat.sandbox.set_behavior("acctB", "busy");
        let mut run = chat.command(SESSION).process_group(0).spawn().expect("run");
        wait_until(resume.name, || chat.busy_on_b().is_some());
        wrapper_is_ready(&chat);
        let cli = chat.busy_on_b().expect("pid");
        let wrapper = i32::try_from(run.id()).expect("pid");
        let (the_wrapper, the_cli, the_group) =
            (("wrapper", wrapper), ("CLI", cli), ("group", -wrapper));
        for (stops, goes_on) in [
            (the_wrapper, the_wrapper),
            (the_wrapper, the_group),
            (the_cli, the_cli),
            (the_cli, the_wrapper),
            (the_cli, the_group),
            (the_group, the_wrapper),
        ] {
            let case = format!("{} {} {}", resume.name, stops.0, goes_on.0);
            for (signal, (_, told), stopped) in [
                (Signal::SIGSTOP, stops, true),
                (Signal::SIGCONT, goes_on, false),
            ] {
                kill(Pid::from_raw(told), signal).expect("signal");
                let both = || is_stopped(wrapper) == stopped && is_stopped(cli) == stopped;
                wait_until(&format!("{case} {signal}"), both);
                std::thread::sleep(Duration::from_millis(100));
                assert!(both(), "{case} {signal}");
            }
        }
        chat.sandbox.set_behavior("acctB", "ok");
        assert!(run.wait().expect("wait").success(), "{}", resume.name);
        assert_eq!(chat.home(), "acctB", "{}", resume.name);
    }
}

#[cfg(target_os = "linux")]
fn is_stopped(pid: i32) -> bool {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).expect("status");
    status.contains("\nState:\tT")
}

/// Somebody starts a long run with `nohup`, closes the terminal and reads the answer later.
#[cfg(target_os = "linux")]
#[test]
fn a_nohup_run_away_from_home_outlives_its_terminal() {
    for resume in [&CODEX_EXEC, &CLAUDE_PRINT, &ANTIGRAVITY_TEXT] {
        for tail in ["", " &"] {
            let case = format!("{}{tail}", resume.name);
            let chat = a_is_out(resume, "home-nohup");
            chat.sandbox.set_behavior("acctB", "busy");
            let answer = chat.sandbox.root.join("answer");
            let wrapper = crate::sandbox::wrapper_exe();
            let args = [resume.args, &[SESSION]].concat().join(" ");
            let mut shell = Shell::open(&chat);
            shell.types("echo $$ > \"$FAKE_DIR/shell.pid\"\n");
            shell.types(&format!(
                "/usr/bin/nohup '{}' {args} > '{}' 2>&1{tail}\n",
                wrapper.display(),
                answer.display()
            ));
            wait_until(&case, || chat.busy_on_b().is_some());
            let pid = chat.sandbox.fake_note("shell.pid");
            let shell_runs = PathBuf::from(format!("/proc/{}", pid.trim()));
            assert!(shell_runs.exists(), "{case}");
            drop(shell);
            wait_until(&case, || !shell_runs.exists());
            std::thread::sleep(Duration::from_millis(60));
            assert_eq!(chat.home(), "acctA", "{case}");

            chat.sandbox.set_behavior("acctB", "ok");
            let read = || std::fs::read(&answer).expect("answer");
            let bytes = b"acct=acctB\nraw\x00\xff\n";
            wait_until(&case, || {
                read().windows(bytes.len()).any(|part| part == bytes)
            });
            wait_until(&case, || chat.home() == "acctB");
            assert_eq!(chat.resumes_on(), "acctB", "{case}");
        }
    }
}

/// The CLI runs at once, which can be before the wrapper holds what the terminal stops a group with. While it starts the CLI,
/// it holds every signal.
#[cfg(target_os = "linux")]
fn wrapper_is_ready(chat: &Chat) {
    let field = |pid: &str, name: &str| {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        let line = status.lines().find_map(|line| line.strip_prefix(name))?;
        Some(line.trim().to_owned())
    };
    wait_until("the wrapper holds only those", || {
        let wrapper = field(&chat.sandbox.fake_note("acctB.pid"), "PPid:");
        let held = wrapper.and_then(|wrapper| field(&wrapper, "SigBlk:"));
        held.is_some_and(|mask| mask == "0000000000380000")
    });
}

#[cfg(target_os = "linux")]
#[test]
fn a_cli_that_ctrl_z_does_not_stop_keeps_the_terminal() {
    let chat = a_is_out(&CLAUDE_INTERACTIVE, "home-hold");
    let mut shell = Shell::open(&chat);
    shell.resumes(&chat, "");
    wrapper_is_ready(&chat);
    shell.types("hold\n");
    shell.waits_for("acctB got hold", 1);
    for round in 1..=5 {
        shell.types("\x1a");
        std::thread::sleep(Duration::from_millis(50));
        shell.types(&format!("line-{round}\n"));
        shell.waits_for(&format!("acctB got line-{round}"), 1);
    }
    assert_eq!(shell.times("Stopped"), 0);
}

/// The terminal stops a group in the background that reads there.
#[cfg(target_os = "linux")]
#[test]
fn one_fg_brings_a_cli_to_the_front_that_read_in_the_background() {
    for _ in 0..10 {
        let chat = a_is_out(&CLAUDE_INTERACTIVE, "home-background");
        let mut shell = Shell::open(&chat);
        shell.resumes(&chat, " &");
        let started = Instant::now();
        while shell.times("Stopped") == 0 {
            assert!(started.elapsed() < Duration::from_secs(10));
            shell.types("jobs\n");
            std::thread::sleep(Duration::from_millis(20));
        }
        shell.types("echo at-$((1+1))\n");
        shell.waits_for("at-2", 1);
        let before = shell.times("Stopped");
        shell.types("fg\nline\n");
        shell.waits_for("acctB got line", 1);
        assert_eq!(shell.times("Stopped"), before);
    }
}

/// A sign-in screen that was put aside for an hour has not lasted for a minute.
#[cfg(target_os = "linux")]
#[test]
fn the_time_a_session_is_stopped_does_not_make_it_last() {
    let chat = a_is_out(&CLAUDE_INTERACTIVE, "home-stopped-time");
    let mut shell = Shell::open(&chat);
    shell.types("export HARNESS_SWITCH_TEST_SETTLED_MS=1500\n");
    shell.resumes(&chat, "");
    shell.types("\x1a");
    shell.waits_for("Stopped", 1);
    std::thread::sleep(Duration::from_millis(1_700));
    shell.types("fg\nline\n");
    shell.waits_for("acctB got line", 1);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(chat.home(), "acctA");
    wait_until("it lasts", || chat.home() == "acctB");
}

/// Some CLIs stop only themselves on Ctrl-Z. The shell sees the wrapper, so that has to stop too, and go on again.
#[cfg(unix)]
#[test]
fn a_cli_that_stops_itself_stops_the_wrapper_and_goes_on_with_it() {
    use nix::sys::signal::{Signal, kill};
    use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
    use nix::unistd::Pid;
    for resume in plain_resumes() {
        let chat = a_is_out(resume, "home-stop");
        chat.sandbox.set_behavior("acctB", "suspended");
        let mut command = chat.command(SESSION);
        let mut run = command.stdout(Stdio::null()).spawn().expect("run");
        let wrapper = Pid::from_raw(i32::try_from(run.id()).expect("pid"));
        let seen = waitpid(wrapper, Some(WaitPidFlag::WUNTRACED)).expect("wait");
        let stopped = WaitStatus::Stopped(wrapper, Signal::SIGSTOP);
        assert_eq!(seen, stopped, "{}", resume.name);
        assert_eq!(chat.home(), "acctA", "{}", resume.name);
        kill(wrapper, Signal::SIGCONT).expect("go on");
        assert!(run.wait().expect("wait").success(), "{}", resume.name);
        assert_eq!(chat.home(), "acctB", "{}", resume.name);
    }
}

/// Closing the terminal ends a good session by a signal, and it can last for hours before.
#[cfg(target_os = "linux")]
#[test]
fn an_interactive_session_that_lasts_moves_the_chat_and_a_print_run_does_not() {
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;
    for resume in plain_resumes() {
        let interactive = [CLAUDE_INTERACTIVE.name, CODEX_INTERACTIVE.name];
        let interactive = interactive.contains(&resume.name);
        for (at_a_terminal, settled, home) in [
            (true, "50", if interactive { "acctB" } else { "acctA" }),
            (true, "60000", "acctA"),
            // Without one, the CLI has nobody to be interactive with.
            (false, "50", "acctA"),
        ] {
            let case = format!("{} terminal={at_a_terminal} {settled}", resume.name);
            let chat = a_is_out(resume, "home-lasts");
            chat.sandbox.set_behavior("acctB", "busy");
            let mut command = if at_a_terminal {
                let args = [resume.args, &[SESSION]].concat();
                chat.sandbox.wrapper_at_a_terminal(&args)
            } else {
                chat.command(SESSION)
            };
            let mut run = command
                .env("HARNESS_SWITCH_TEST_SETTLED_MS", settled)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("run");
            wait_until(&case, || chat.busy_on_b().is_some());
            if home == "acctB" {
                wait_until(&case, || chat.home() == home);
            } else {
                std::thread::sleep(Duration::from_millis(150));
            }
            assert_eq!(chat.home(), home, "{case}");
            let cli = Pid::from_raw(chat.busy_on_b().expect("its pid"));
            kill(cli, Signal::SIGHUP).expect("close the terminal");
            assert!(!run.wait().expect("wait").success(), "{case}");
            assert_eq!(chat.home(), home, "{case}");
        }
    }
}

/// A caller that ignores SIGCHLD passes that on. The system then forgets how a process ended that nobody waits for.
#[cfg(target_os = "linux")]
#[test]
fn a_chat_away_from_home_ends_as_its_cli_did_when_the_caller_ignores_sigchld() {
    for resume in resumes().filter(|resume| !resume.printed_as_json()) {
        for (behavior, code, home) in [("ok", 0, "acctB"), ("failing", 3, "acctA")] {
            let chat = a_is_out(resume, "home-sigchld");
            chat.sandbox.set_behavior("acctB", behavior);
            let ignoring = ["/usr/bin/env", "--ignore-signal=CHLD"];
            let mut command = chat.sandbox.wrapper(&ignoring.map(Into::into));
            command.args(resume.args).arg(SESSION).stdin(Stdio::null());
            let output = command.output().expect("run");
            let name = resume.name;
            assert_eq!(output.status.code(), Some(code), "{name}: {output:?}");
            assert_eq!(chat.home(), home, "{name}");
        }
    }
}
