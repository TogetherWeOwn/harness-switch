//! An existing chat returns to the account it last ran on, and leaves only when that account cannot serve it.

use std::io::Write;
use std::process::Stdio;

use harness_switch::clock;
use harness_switch::sessions::Sessions;
use harness_switch::usage::AccountId;

use crate::sandbox::{INITIALIZE, SESSION, Sandbox, user_message};

const HOUR: i64 = 3_600;
const DAY: i64 = 24 * HOUR;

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
    args: &["agy", "-p", "hi", "--output-format", "json", "-r"],
    on_stdin: false,
};

/// Added Antigravity accounts work on Linux only.
fn resumes() -> impl Iterator<Item = &'static Resume> {
    [&CLAUDE_PRINT, &CLAUDE_STREAM, &ANTIGRAVITY_PRINT]
        .into_iter()
        .filter(|resume| resume.cli != "antigravity" || cfg!(target_os = "linux"))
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

    /// The account a start with `session` runs on.
    fn start(&self, session: &str) -> String {
        let mut wrapper = self
            .sandbox
            .wrapper(&[])
            .args(self.resume.args)
            .arg(session)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start wrapper");
        let mut stdin = wrapper.stdin.take().expect("stdin");
        if self.resume.on_stdin {
            let lines = format!("{}\n{}\n", INITIALIZE.trim_end(), user_message("hi"));
            stdin.write_all(lines.as_bytes()).expect("send a turn");
        }
        drop(stdin);
        let output = wrapper.wait_with_output().expect("output");
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        ["acctA", "acctB"]
            .into_iter()
            .find(|name| {
                stdout.contains(&format!("acct={name}"))
                    || stdout.contains(&format!("ok from {name}"))
            })
            .unwrap_or_else(|| panic!("{}: no account ran: {output:?}", self.resume.name))
            .to_owned()
    }

    fn resumes_on(&self) -> String {
        self.start(SESSION)
    }

    fn new_chat_starts_on(&self) -> String {
        self.start("1c9f7b63-4e8f-4b2a-9d35-7a2f0e8c6b41")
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
                _ => {}
            }
            assert_eq!(chat.resumes_on(), "acctB", "{} {why}", resume.name);
            let log = chat.sandbox.decision_log();
            let moved = format!("pick account=acctB reason={reason} ");
            assert!(log.contains(&moved), "no `{moved}` in\n{log}");

            // The old account opens again and is now the strategy's choice.
            std::fs::remove_file(store.file(&a)).expect("forget the limit");
            chat.uses("acctA", 0.0, DAY);
            chat.last_ran_on("acctB", 5 * HOUR);
            assert_eq!(chat.resumes_on(), "acctB", "{} {why}", resume.name);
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
