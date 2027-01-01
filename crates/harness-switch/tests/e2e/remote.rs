//! End-to-end tests for `harness-switch run check|start|next|record|end` with planted `hs-fake-cli`.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::process::{Output, Stdio};
use std::sync::Barrier;
use std::thread;

use harness_switch::clock;
use harness_switch::sessions::Sessions;
use harness_switch::usage::AccountId;
use serde_json::Value;

use crate::sandbox::{Host, Running, Sandbox};

const SESSION_A: &str = "5f4f5ae2-9519-40ca-add4-f76886ed463d";
const SESSION_B: &str = "9a2e4b71-0c3d-4f68-b5a7-2d8e1c6f4a93";
const CODEX_SMALL: &str = "gpt-6-luna\tGPT-6-Luna\n";
const CODEX_LARGE: &str = "gpt-6.3-astra\tGPT-6.3-Astra\ngpt-6-luna\tGPT-6-Luna\n";
#[cfg(target_os = "linux")]
const AGY_SMALL: &str = "gemini-helium-low\tGemini Helium (Low)\n";
#[cfg(target_os = "linux")]
const AGY_LARGE: &str =
    "gemini-4-neon-low\tGemini Neon (Low)\ngemini-helium-low\tGemini Helium (Low)\n";

fn run(sandbox: &Sandbox, args: &[&str]) -> Output {
    sandbox
        .wrapper(&[])
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .args(args)
        .output()
        .expect("run wrapper")
}

fn run_with_stdin(sandbox: &Sandbox, args: &[&str], input: &str) -> Output {
    let mut child = sandbox
        .wrapper(&[])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .args(args)
        .spawn()
        .expect("spawn wrapper");
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input.as_bytes()).expect("write stdin");
    }
    child.wait_with_output().expect("wait wrapper")
}

fn json_of(output: &Output) -> Value {
    let text = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(&text).unwrap_or_else(|err| {
        let stderr = String::from_utf8_lossy(&output.stderr);
        panic!("invalid JSON ({err}): stdout={text:?} stderr={stderr:?}")
    })
}

fn printed(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn prioritized_sandbox(name: &str, cli: &'static str, accounts: &[&str], extra: &str) -> Sandbox {
    let sandbox = Sandbox::for_cli(name, cli);
    sandbox.write_config(accounts);
    let mut config = fs::read_to_string(&sandbox.config).expect("config");
    config.push_str(extra);
    for (place, account) in accounts.iter().enumerate() {
        config.push_str(&format!("[{cli}.accounts.{account}]\npriority = {place}\n"));
    }
    sandbox.write_raw_config(&config);
    sandbox
}

fn model_sandbox(name: &str, cli: &'static str, plans: &[(&str, Option<&str>)]) -> Sandbox {
    let names: Vec<&str> = plans.iter().map(|(acct, _)| *acct).collect();
    let sandbox = prioritized_sandbox(name, cli, &names, "prime_idle_windows = false\n");
    for (account, models) in plans {
        if let Some(models) = models {
            fs::write(sandbox.fake_dir.join(format!("{account}.models")), models)
                .expect("write models");
        }
        sandbox
            .store()
            .expire(&AccountId::new(*account))
            .expect("expire");
    }
    sandbox
}

fn claude_rejected_line(resets_at: i64, session: Option<&str>) -> String {
    let session_part = session
        .map(|sid| format!(r#","session_id":"{sid}""#))
        .unwrap_or_default();
    format!(
        r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"rejected","resetsAt":{resets_at},"rateLimitType":"five_hour","overageStatus":"rejected","isUsingOverage":false,"unifiedWindows":{{"five_hour":{{"utilization":1,"resetsAt":{resets_at},"status":"rejected"}}}}}},"uuid":"d4b7e1a0-6f23-4c9a-8e51-3a0c9b7d2f68"{session_part}}}"#
    )
}

fn status_account(sandbox: &Sandbox, account: &str) -> Value {
    let out = run(sandbox, &["status", sandbox.cli, "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", printed(&out));
    let doc = json_of(&out);
    doc["clis"][0]["accounts"]
        .as_array()
        .expect("accounts array")
        .iter()
        .find(|entry| entry["account"] == account)
        .cloned()
        .expect("account in status")
}

// Scenario 1: Model missing on an account (Codex, Antigravity on Linux, Claude model weekly bucket)
#[test]
fn remote_pick_skips_accounts_lacking_the_model_and_refuses_when_none_can_serve_it() {
    let sandbox = model_sandbox(
        "remote-model-codex",
        "codex",
        &[("acctA", Some(CODEX_SMALL)), ("acctB", Some(CODEX_LARGE))],
    );
    let check = run(
        &sandbox,
        &[
            "run",
            "check",
            "codex",
            "--model",
            "gpt-6.3-astra",
            "--json",
        ],
    );
    assert_eq!(check.status.code(), Some(0), "{}", printed(&check));
    let body = json_of(&check);
    assert_eq!(body["available"], true);
    assert_eq!(body["account"], "acctB");

    let start = run(
        &sandbox,
        &[
            "run",
            "start",
            "codex",
            "job-model-1",
            "--model",
            "gpt-6.3-astra",
            "--json",
        ],
    );
    assert_eq!(start.status.code(), Some(0), "{}", printed(&start));
    assert_eq!(json_of(&start)["account"], "acctB");

    // When only acctA (which lacks the model) is allowed, refuse with exit 75.
    let denied = run(
        &sandbox,
        &[
            "run",
            "start",
            "codex",
            "job-model-2",
            "--model",
            "gpt-6.3-astra",
            "--allow",
            "acctA",
            "--json",
        ],
    );
    assert_eq!(denied.status.code(), Some(75), "{}", printed(&denied));
    let denied_body = json_of(&denied);
    assert_eq!(denied_body["available"], false);
    assert_eq!(denied_body["reason"], "no-account-has-model");

    // When acctB is full, refuse with exit 75 (`all-full`) instead of falling back to acctA.
    let now = clock::now();
    sandbox.seed("acctB", &[], Some(now + 1_800));
    let full = run(
        &sandbox,
        &[
            "run",
            "start",
            "codex",
            "job-model-3",
            "--model",
            "gpt-6.3-astra",
            "--json",
        ],
    );
    assert_eq!(full.status.code(), Some(75), "{}", printed(&full));
    let full_body = json_of(&full);
    assert_eq!(full_body["available"], false);
    assert_eq!(full_body["reason"], "all-full");
    assert_eq!(full_body["free_at"], clock::rfc3339(now + 1_800));
}

#[cfg(target_os = "linux")]
#[test]
fn remote_pick_respects_antigravity_model_access() {
    let sandbox = model_sandbox(
        "remote-model-agy",
        "antigravity",
        &[("acctA", Some(AGY_SMALL)), ("acctB", Some(AGY_LARGE))],
    );
    let check = run(
        &sandbox,
        &[
            "run",
            "check",
            "agy",
            "--model",
            "gemini-4-neon-low",
            "--json",
        ],
    );
    assert_eq!(check.status.code(), Some(0), "{}", printed(&check));
    assert_eq!(json_of(&check)["account"], "acctB");

    let start = run(
        &sandbox,
        &[
            "run",
            "start",
            "agy",
            "job-agy-1",
            "--model",
            "gemini-4-neon-low",
            "--json",
        ],
    );
    assert_eq!(start.status.code(), Some(0), "{}", printed(&start));
    assert_eq!(json_of(&start)["account"], "acctB");

    let denied = run(
        &sandbox,
        &[
            "run",
            "start",
            "agy",
            "job-agy-2",
            "--model",
            "gemini-4-neon-low",
            "--allow",
            "acctA",
            "--json",
        ],
    );
    assert_eq!(denied.status.code(), Some(75), "{}", printed(&denied));
    assert_eq!(json_of(&denied)["reason"], "no-account-has-model");
}

#[test]
fn remote_pick_avoids_claude_full_model_weekly_bucket_only_for_that_family() {
    let sandbox = prioritized_sandbox(
        "remote-claude-model-week",
        "claude",
        &["acctA", "acctB"],
        "prime_idle_windows = false\n",
    );
    let now = clock::now();
    sandbox.seed(
        "acctA",
        &[
            ("seven_day_opus", 1.0, now + 86_400),
            ("seven_day", 0.2, now + 86_400),
        ],
        None,
    );
    sandbox.seed("acctB", &[("seven_day", 0.2, now + 86_400)], None);

    let opus = run(
        &sandbox,
        &[
            "run", "start", "claude", "job-opus", "--model", "opus", "--json",
        ],
    );
    assert_eq!(opus.status.code(), Some(0), "{}", printed(&opus));
    assert_eq!(json_of(&opus)["account"], "acctB");

    let sonnet = run(
        &sandbox,
        &[
            "run",
            "start",
            "claude",
            "job-sonnet",
            "--model",
            "sonnet",
            "--json",
        ],
    );
    assert_eq!(sonnet.status.code(), Some(0), "{}", printed(&sonnet));
    assert_eq!(json_of(&sonnet)["account"], "acctA");
}

// Scenario 2: All accounts full
#[test]
fn remote_check_and_start_refuse_with_soonest_free_at_when_all_accounts_full() {
    let sandbox = prioritized_sandbox(
        "remote-all-full",
        "claude",
        &["acctA", "acctB"],
        "prime_idle_windows = false\n",
    );
    let now = clock::now();
    sandbox.seed("acctA", &[("five_hour", 1.0, now + 7_200)], None);
    sandbox.seed("acctB", &[("five_hour", 1.0, now + 1_800)], None);
    let expected_free = clock::rfc3339(now + 1_800);

    let check = run(&sandbox, &["run", "check", "claude", "--json"]);
    assert_eq!(check.status.code(), Some(75), "{}", printed(&check));
    let check_json = json_of(&check);
    assert_eq!(check_json["available"], false);
    assert_eq!(check_json["reason"], "all-full");
    assert_eq!(check_json["free_at"], expected_free);

    let start = run(&sandbox, &["run", "start", "claude", "job-full", "--json"]);
    assert_eq!(start.status.code(), Some(75), "{}", printed(&start));
    let start_json = json_of(&start);
    assert_eq!(start_json["available"], false);
    assert_eq!(start_json["reason"], "all-full");
    assert_eq!(start_json["free_at"], expected_free);

    let sessions = Sessions::new(&sandbox.state, "claude");
    assert!(sessions.active_runs(clock::now()).is_empty());
    assert!(sessions.recent_starts(clock::now()).is_empty());
    assert!(!sessions.runs_dir().join("job-full.json").exists());
}

// Scenario 3: Two requests at once (concurrency safety + active cap + storm spread)
#[test]
fn concurrent_remote_starts_never_share_a_capped_place_and_spread_on_storm_limit() {
    let sandbox = prioritized_sandbox(
        "remote-concurrent-caps",
        "claude",
        &["acctA", "acctB"],
        "strategy = 'fill-first'\nprime_idle_windows = false\n",
    );
    let gate = Barrier::new(3);
    let results: Vec<(Option<i32>, Value)> = thread::scope(|scope| {
        let handles: Vec<_> = ["job-c1", "job-c2", "job-c3"]
            .into_iter()
            .map(|id| {
                let gate = &gate;
                let sandbox = &sandbox;
                scope.spawn(move || {
                    gate.wait();
                    let out = run(
                        sandbox,
                        &[
                            "run", "start", "claude", id, "--allow", "acctA=1", "--allow",
                            "acctB=1", "--json",
                        ],
                    );
                    (out.status.code(), json_of(&out))
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("join"))
            .collect()
    });

    let mut picked = BTreeSet::new();
    let mut busy_count = 0;
    for (code, body) in &results {
        match code {
            Some(0) => {
                assert_eq!(body["available"], true);
                picked.insert(body["account"].as_str().expect("account").to_owned());
            }
            Some(75) => {
                assert_eq!(body["available"], false);
                assert_eq!(body["reason"], "all-busy");
                assert!(body["free_at"].is_string(), "{body}");
                busy_count += 1;
            }
            other => panic!("unexpected exit {other:?}: {body}"),
        }
    }
    assert_eq!(
        picked,
        BTreeSet::from(["acctA".to_owned(), "acctB".to_owned()])
    );
    assert_eq!(busy_count, 1);

    // Also test storm-control spread at a barrier with storm_starts_per_minute = 1 (same priority).
    let storm = Sandbox::for_cli("remote-concurrent-storm", "claude");
    storm.write_config(&["acctA", "acctB"]);
    let mut storm_cfg = fs::read_to_string(&storm.config).expect("config");
    storm_cfg.push_str(
        "strategy = 'fill-first'\nprime_idle_windows = false\nstorm_starts_per_minute = 1\n",
    );
    storm.write_raw_config(&storm_cfg);
    let gate = Barrier::new(2);
    let storm_picked: BTreeSet<String> = thread::scope(|scope| {
        let handles: Vec<_> = ["job-s1", "job-s2"]
            .into_iter()
            .map(|id| {
                let gate = &gate;
                let storm = &storm;
                scope.spawn(move || {
                    gate.wait();
                    let out = run(storm, &["run", "start", "claude", id, "--json"]);
                    assert_eq!(out.status.code(), Some(0), "{}", printed(&out));
                    json_of(&out)["account"]
                        .as_str()
                        .expect("account")
                        .to_owned()
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("join"))
            .collect()
    });
    assert_eq!(
        storm_picked,
        BTreeSet::from(["acctA".to_owned(), "acctB".to_owned()])
    );
}

// Scenario 4: Repeated requests (sequential + concurrent start, repeated end, repeated next)
#[test]
fn repeated_start_next_and_end_are_idempotent_without_double_counting() {
    let sandbox = prioritized_sandbox(
        "remote-idempotent",
        "claude",
        &["acctA", "acctB"],
        "strategy = 'fill-first'\nprime_idle_windows = false\n",
    );

    // Sequential duplicate run start
    let first = run(
        &sandbox,
        &[
            "run",
            "start",
            "claude",
            "job-dup",
            "--model",
            "sonnet",
            "--session",
            SESSION_A,
            "--allow",
            "acctA=1",
            "--json",
        ],
    );
    assert_eq!(first.status.code(), Some(0), "{}", printed(&first));
    let first_json = json_of(&first);
    assert_eq!(first_json["account"], "acctA");
    assert_eq!(first_json["reused"], false);

    let second = run(
        &sandbox,
        &[
            "run",
            "start",
            "claude",
            "job-dup",
            "--model",
            "sonnet",
            "--session",
            SESSION_A,
            "--allow",
            "acctA=1",
            "--json",
        ],
    );
    assert_eq!(second.status.code(), Some(0), "{}", printed(&second));
    let second_json = json_of(&second);
    assert_eq!(second_json["account"], "acctA");
    assert_eq!(second_json["expires_at"], first_json["expires_at"]);
    assert_eq!(second_json["reused"], true);

    // Mismatched model on active run id is rejected with exit 2.
    let mismatch = run(
        &sandbox,
        &[
            "run",
            "start",
            "claude",
            "job-dup",
            "--model",
            "opus",
            "--session",
            SESSION_A,
            "--json",
        ],
    );
    assert_eq!(mismatch.status.code(), Some(2), "{}", printed(&mismatch));

    let sessions = Sessions::new(&sandbox.state, "claude");
    let acct_a = AccountId::new("acctA");
    assert_eq!(sessions.active_runs(clock::now()).get(&acct_a), Some(&1));
    assert_eq!(sessions.recent_starts(clock::now()).get(&acct_a), Some(&1));

    // Repeated run next --step 1
    let sw1 = run(
        &sandbox,
        &["run", "next", "claude", "job-dup", "--step", "1", "--json"],
    );
    assert_eq!(sw1.status.code(), Some(0), "{}", printed(&sw1));
    let sw1_json = json_of(&sw1);
    assert_eq!(sw1_json["account"], "acctB");
    assert_eq!(sw1_json["previous_account"], "acctA");
    assert_eq!(sw1_json["moves"], 1);
    assert_eq!(sw1_json["reused"], false);

    let sw1_retry = run(
        &sandbox,
        &["run", "next", "claude", "job-dup", "--step", "1", "--json"],
    );
    assert_eq!(sw1_retry.status.code(), Some(0), "{}", printed(&sw1_retry));
    let sw1_retry_json = json_of(&sw1_retry);
    assert_eq!(sw1_retry_json["account"], "acctB");
    assert_eq!(sw1_retry_json["previous_account"], "acctA");
    assert_eq!(sw1_retry_json["moves"], 1);
    assert_eq!(sw1_retry_json["reused"], true);

    // Repeated run end
    let end1 = run(&sandbox, &["run", "end", "claude", "job-dup", "--json"]);
    assert_eq!(end1.status.code(), Some(0), "{}", printed(&end1));
    assert_eq!(json_of(&end1)["already_ended"], false);

    let end2 = run(&sandbox, &["run", "end", "claude", "job-dup", "--json"]);
    assert_eq!(end2.status.code(), Some(0), "{}", printed(&end2));
    assert_eq!(json_of(&end2)["already_ended"], true);

    // Restarting an already-ended run id fails with exit 1.
    let restart = run(&sandbox, &["run", "start", "claude", "job-dup", "--json"]);
    assert_eq!(restart.status.code(), Some(1), "{}", printed(&restart));

    // Concurrent duplicate run start at a barrier
    let race = prioritized_sandbox(
        "remote-idempotent-race",
        "claude",
        &["acctA", "acctB"],
        "strategy = 'fill-first'\nprime_idle_windows = false\n",
    );
    let gate = Barrier::new(4);
    let raced: Vec<Value> = thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let gate = &gate;
                let race = &race;
                scope.spawn(move || {
                    gate.wait();
                    let out = run(
                        race,
                        &[
                            "run", "start", "claude", "job-race", "--allow", "acctA=1", "--allow",
                            "acctB=1", "--json",
                        ],
                    );
                    assert_eq!(out.status.code(), Some(0), "{}", printed(&out));
                    json_of(&out)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("join"))
            .collect()
    });
    let accounts: BTreeSet<&str> = raced
        .iter()
        .map(|v| v["account"].as_str().expect("account"))
        .collect();
    assert_eq!(accounts.len(), 1);
    assert_eq!(raced.iter().filter(|v| v["reused"] == false).count(), 1);
    assert_eq!(raced.iter().filter(|v| v["reused"] == true).count(), 3);
    let race_sessions = Sessions::new(&race.state, "claude");
    let total_active: u32 = race_sessions.active_runs(clock::now()).values().sum();
    let total_starts: u32 = race_sessions.recent_starts(clock::now()).values().sum();
    assert_eq!(total_active, 1);
    assert_eq!(total_starts, 1);
}

fn expire_run(sandbox: &Sandbox, cli: &str, run_id: &str) {
    let path = Sessions::new(&sandbox.state, cli)
        .runs_dir()
        .join(format!("{run_id}.json"));
    let mut record: Value =
        serde_json::from_slice(&fs::read(&path).expect("read run record")).expect("parse run");
    record["expires_at"] = Value::from(clock::now() - 1);
    fs::write(&path, serde_json::to_vec(&record).expect("encode run")).expect("write run");
}

// Scenario 5: A run that never reports its end expires by TTL
#[test]
fn remote_run_without_end_expires_by_ttl_and_frees_its_place() {
    let sandbox = prioritized_sandbox(
        "remote-ttl",
        "claude",
        &["acctA"],
        "prime_idle_windows = false\n",
    );
    let started_before = clock::now();
    let start = run(
        &sandbox,
        &[
            "run",
            "start",
            "claude",
            "job-ttl-1",
            "--allow",
            "acctA=1",
            "--ttl",
            "3600",
            "--json",
        ],
    );
    let started_after = clock::now();
    assert_eq!(start.status.code(), Some(0), "{}", printed(&start));
    let body = json_of(&start);
    let expires_at = clock::parse_rfc3339_utc(body["expires_at"].as_str().expect("expires_at"))
        .expect("parse expires_at");
    assert!(
        (started_before + 3_600..=started_after + 3_600).contains(&expires_at),
        "expires_at {expires_at} not in [{}..={}]",
        started_before + 3_600,
        started_after + 3_600
    );

    let before = status_account(&sandbox, "acctA");
    assert_eq!(before["sessions"], 1);
    assert_eq!(before["active_runs"], 1);

    let blocked = run(
        &sandbox,
        &[
            "run",
            "start",
            "claude",
            "job-ttl-2",
            "--allow",
            "acctA=1",
            "--json",
        ],
    );
    assert_eq!(blocked.status.code(), Some(75), "{}", printed(&blocked));
    assert_eq!(json_of(&blocked)["reason"], "all-busy");

    // Simulate time passing past `expires_at` with no `run end`, independent of runner speed.
    expire_run(&sandbox, "claude", "job-ttl-1");

    let after = status_account(&sandbox, "acctA");
    assert_eq!(after["sessions"], 0);
    assert_eq!(after["active_runs"], 0);

    let next = run(
        &sandbox,
        &[
            "run",
            "start",
            "claude",
            "job-ttl-3",
            "--allow",
            "acctA=1",
            "--ttl",
            "1",
            "--json",
        ],
    );
    assert_eq!(next.status.code(), Some(0), "{}", printed(&next));
    let next_body = json_of(&next);
    assert_eq!(next_body["account"], "acctA");
    let next_exp = clock::parse_rfc3339_utc(next_body["expires_at"].as_str().expect("expires_at"))
        .expect("parse next expires_at");
    assert!(next_exp <= clock::now() + 2);
}

// Scenario 6: Full account or model refusal reported by a remote run is avoided by a local start
#[test]
fn full_account_and_model_refusal_reported_by_remote_run_are_avoided_locally() {
    // 6a. Claude limit via `run record` (stdin) -> local `claude -p` avoids acctA.
    let claude = prioritized_sandbox(
        "remote-local-claude",
        "claude",
        &["acctA", "acctB"],
        "strategy = 'fill-first'\nprime_idle_windows = false\n",
    );
    let start = run(&claude, &["run", "start", "claude", "job-cl", "--json"]);
    assert_eq!(start.status.code(), Some(0), "{}", printed(&start));
    assert_eq!(json_of(&start)["account"], "acctA");

    let path = Sessions::new(&claude.state, "claude")
        .runs_dir()
        .join("job-cl.json");
    let mut record: Value =
        serde_json::from_slice(&fs::read(&path).expect("run record")).expect("run JSON");
    let started = clock::now() - 60;
    record["started_at"] = started.into();
    fs::write(&path, record.to_string()).expect("earlier run start");

    let limit_line = claude_rejected_line(clock::now() + 3_600, None);
    let rec = run_with_stdin(
        &claude,
        &["run", "record", "claude", "job-cl", "--json"],
        &format!("{limit_line}\n"),
    );
    assert_eq!(rec.status.code(), Some(0), "{}", printed(&rec));
    let rec_json = json_of(&rec);
    assert_eq!(rec_json["limited"], true);
    assert_eq!(rec_json["signals"], 1);
    let account = status_account(&claude, "acctA");
    assert_eq!(account["windows"][0]["observed_at"], started);

    let end = run(&claude, &["run", "end", "claude", "job-cl", "--json"]);
    assert_eq!(end.status.code(), Some(0), "{}", printed(&end));

    let local = run(
        &claude,
        &[
            "claude",
            "-p",
            "hi",
            "--output-format",
            "stream-json",
            "--verbose",
        ],
    );
    assert_eq!(local.status.code(), Some(0), "{}", printed(&local));
    assert!(
        printed(&local).contains("ok from acctB"),
        "{}",
        printed(&local)
    );

    // 6b. Codex limit via `run end --output <file>` -> local `codex exec --json` avoids acctA.
    let codex = prioritized_sandbox(
        "remote-local-codex",
        "codex",
        &["acctA", "acctB"],
        "strategy = 'fill-first'\nprime_idle_windows = false\n",
    );
    let start = run(&codex, &["run", "start", "codex", "job-cx", "--json"]);
    assert_eq!(start.status.code(), Some(0), "{}", printed(&start));
    assert_eq!(json_of(&start)["account"], "acctA");

    let out_file = codex.temp.join("codex-limit.jsonl");
    fs::write(
        &out_file,
        "{\"type\":\"turn.failed\",\"error\":{\"message\":\"You've hit your usage limit. Try again at Dec 9th, 2099 3:04 AM.\"}}\n",
    )
    .expect("write codex limit");
    let end = run(
        &codex,
        &[
            "run",
            "end",
            "codex",
            "job-cx",
            "--output",
            out_file.to_str().expect("path"),
            "--json",
        ],
    );
    assert_eq!(end.status.code(), Some(0), "{}", printed(&end));

    let local = run(&codex, &["codex", "exec", "--json", "hi"]);
    assert_eq!(local.status.code(), Some(0), "{}", printed(&local));
    assert!(
        printed(&local).contains("ok from acctB"),
        "{}",
        printed(&local)
    );

    // 6c. Codex model refusal via `run record` -> local start on that model avoids acctA.
    let refuse = prioritized_sandbox(
        "remote-local-refuse",
        "codex",
        &["acctA", "acctB"],
        "strategy = 'fill-first'\nprime_idle_windows = false\n",
    );
    let start = run(
        &refuse,
        &[
            "run",
            "start",
            "codex",
            "job-ref",
            "--model",
            "gpt-6.3-astra",
            "--json",
        ],
    );
    assert_eq!(start.status.code(), Some(0), "{}", printed(&start));
    assert_eq!(json_of(&start)["account"], "acctA");

    let refusal_line = r#"{"type":"turn.failed","error":{"message":"The 'gpt-6.3-astra' model is not supported when using Codex with a ChatGPT account."}}"#;
    let rec = run_with_stdin(
        &refuse,
        &["run", "record", "codex", "job-ref", "--json"],
        &format!("{refusal_line}\n"),
    );
    assert_eq!(rec.status.code(), Some(0), "{}", printed(&rec));
    assert_eq!(json_of(&rec)["model_refused"], true);

    let local = run(
        &refuse,
        &["codex", "exec", "--json", "-m", "gpt-6.3-astra", "hi"],
    );
    assert_eq!(local.status.code(), Some(0), "{}", printed(&local));
    assert!(
        printed(&local).contains("ok from acctB"),
        "{}",
        printed(&local)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn antigravity_limit_reported_by_remote_run_is_avoided_by_local_start() {
    let agy = prioritized_sandbox(
        "remote-local-agy",
        "antigravity",
        &["acctA", "acctB"],
        "strategy = 'fill-first'\nprime_idle_windows = false\n",
    );
    let start = run(&agy, &["run", "start", "agy", "job-ag", "--json"]);
    assert_eq!(start.status.code(), Some(0), "{}", printed(&start));
    assert_eq!(json_of(&start)["account"], "acctA");

    let limit_file = agy.temp.join("agy-limit.json");
    fs::write(
        &limit_file,
        include_str!("../fixtures/antigravity_result_limit.json"),
    )
    .expect("write agy limit");
    let rec = run(
        &agy,
        &[
            "run",
            "record",
            "agy",
            "job-ag",
            "--output",
            limit_file.to_str().expect("path"),
            "--json",
        ],
    );
    assert_eq!(rec.status.code(), Some(0), "{}", printed(&rec));
    assert_eq!(json_of(&rec)["limited"], true);

    let local = run(&agy, &["agy", "-p", "hi", "--output-format", "json"]);
    assert_eq!(local.status.code(), Some(0), "{}", printed(&local));
    assert!(
        printed(&local).contains("ok from acctB"),
        "{}",
        printed(&local)
    );
}

// Scenario 7: Mid-run account switch (`run next`)
#[test]
fn mid_run_switch_moves_active_count_reports_soonest_free_at_and_excludes_tried() {
    let sandbox = prioritized_sandbox(
        "remote-switch",
        "claude",
        &["acctA", "acctB"],
        "strategy = 'fill-first'\nprime_idle_windows = false\n",
    );
    let start = run(&sandbox, &["run", "start", "claude", "job-sw", "--json"]);
    assert_eq!(start.status.code(), Some(0), "{}", printed(&start));
    assert_eq!(json_of(&start)["account"], "acctA");

    let now = clock::now();
    let reset_a = now + 1_800;
    let reset_b = now + 7_200;
    let limit_a = sandbox.temp.join("limit-a.jsonl");
    let limit_b = sandbox.temp.join("limit-b.jsonl");
    fs::write(
        &limit_a,
        format!("{}\n", claude_rejected_line(reset_a, None)),
    )
    .expect("write a");
    fs::write(
        &limit_b,
        format!("{}\n", claude_rejected_line(reset_b, None)),
    )
    .expect("write b");

    let step1 = run(
        &sandbox,
        &[
            "run",
            "next",
            "claude",
            "job-sw",
            "--step",
            "1",
            "--output",
            limit_a.to_str().expect("path"),
            "--json",
        ],
    );
    assert_eq!(step1.status.code(), Some(0), "{}", printed(&step1));
    let step1_json = json_of(&step1);
    assert_eq!(step1_json["account"], "acctB");
    assert_eq!(step1_json["previous_account"], "acctA");
    assert_eq!(step1_json["reason"], "switch");
    assert_eq!(step1_json["moves"], 1);
    assert_eq!(step1_json["reused"], false);

    assert_eq!(status_account(&sandbox, "acctA")["active_runs"], 0);
    assert_eq!(status_account(&sandbox, "acctB")["active_runs"], 1);

    // Repeating --step 1 returns acctB with reused=true.
    let step1_retry = run(
        &sandbox,
        &["run", "next", "claude", "job-sw", "--step", "1", "--json"],
    );
    assert_eq!(
        step1_retry.status.code(),
        Some(0),
        "{}",
        printed(&step1_retry)
    );
    let retry_json = json_of(&step1_retry);
    assert_eq!(retry_json["account"], "acctB");
    assert_eq!(retry_json["previous_account"], "acctA");
    assert_eq!(retry_json["moves"], 1);
    assert_eq!(retry_json["reused"], true);

    // Wrong --step exits 2.
    let wrong_step = run(
        &sandbox,
        &["run", "next", "claude", "job-sw", "--step", "3", "--json"],
    );
    assert_eq!(
        wrong_step.status.code(),
        Some(2),
        "{}",
        printed(&wrong_step)
    );

    // Step 2 hits limit on acctB with no 3rd account -> exit 75, all-full, free_at = min(reset_a, reset_b).
    let step2 = run(
        &sandbox,
        &[
            "run",
            "next",
            "claude",
            "job-sw",
            "--step",
            "2",
            "--output",
            limit_b.to_str().expect("path"),
            "--json",
        ],
    );
    assert_eq!(step2.status.code(), Some(75), "{}", printed(&step2));
    let step2_json = json_of(&step2);
    assert_eq!(step2_json["available"], false);
    assert_eq!(step2_json["reason"], "all-full");
    assert_eq!(step2_json["free_at"], clock::rfc3339(reset_a));

    let end = run(&sandbox, &["run", "end", "claude", "job-sw", "--json"]);
    assert_eq!(end.status.code(), Some(0), "{}", printed(&end));
    assert_eq!(json_of(&end)["account"], "acctB");

    // Non-limit switch (e.g. GitHub-only sign-in refused): acctA stays excluded for this run.
    let nolimit = prioritized_sandbox(
        "remote-switch-nolimit",
        "claude",
        &["acctA", "acctB"],
        "strategy = 'fill-first'\nprime_idle_windows = false\n",
    );
    let start = run(&nolimit, &["run", "start", "claude", "job-nl", "--json"]);
    assert_eq!(start.status.code(), Some(0), "{}", printed(&start));
    assert_eq!(json_of(&start)["account"], "acctA");

    let sw1 = run(
        &nolimit,
        &["run", "next", "claude", "job-nl", "--step", "1", "--json"],
    );
    assert_eq!(sw1.status.code(), Some(0), "{}", printed(&sw1));
    assert_eq!(json_of(&sw1)["account"], "acctB");

    let sw2 = run(
        &nolimit,
        &["run", "next", "claude", "job-nl", "--step", "2", "--json"],
    );
    assert_eq!(sw2.status.code(), Some(75), "{}", printed(&sw2));
    assert_eq!(json_of(&sw2)["reason"], "no-eligible-account");
}

// Scenario 8: Conversation affinity across remote and local
#[test]
fn session_affinity_shares_bindings_bidirectionally_between_remote_and_local() {
    let sandbox = prioritized_sandbox(
        "remote-affinity",
        "claude",
        &["acctA", "acctB"],
        "strategy = 'fill-first'\nprime_idle_windows = false\n",
    );

    // Bind SESSION_A to acctB via a local start while acctA is temporarily disabled.
    assert!(
        run(&sandbox, &["account", "disable", "claude", "acctA"])
            .status
            .success()
    );
    let local_init = run(
        &sandbox,
        &[
            "claude",
            "-p",
            "hi",
            "--session-id",
            SESSION_A,
            "--output-format",
            "stream-json",
            "--verbose",
        ],
    );
    assert_eq!(
        local_init.status.code(),
        Some(0),
        "{}",
        printed(&local_init)
    );
    assert!(printed(&local_init).contains("ok from acctB"));
    assert!(
        run(&sandbox, &["account", "enable", "claude", "acctA"])
            .status
            .success()
    );
    sandbox.prefer("acctA");

    // Remote check & start stay on acctB despite acctA having higher priority and preference.
    let check = run(
        &sandbox,
        &["run", "check", "claude", "--session", SESSION_A, "--json"],
    );
    assert_eq!(check.status.code(), Some(0), "{}", printed(&check));
    let check_json = json_of(&check);
    assert_eq!(check_json["account"], "acctB");
    assert_eq!(check_json["reason"], "stay");

    let stay = run(
        &sandbox,
        &[
            "run",
            "start",
            "claude",
            "job-stay",
            "--session",
            SESSION_A,
            "--json",
        ],
    );
    assert_eq!(stay.status.code(), Some(0), "{}", printed(&stay));
    assert_eq!(json_of(&stay)["account"], "acctB");
    assert_eq!(json_of(&stay)["reason"], "stay");
    // Bound session + active remote run on same (acctB, SESSION_A) deduplicate in status.
    assert_eq!(status_account(&sandbox, "acctB")["sessions"], 1);
    assert_eq!(status_account(&sandbox, "acctB")["active_runs"], 1);

    // While job-stay holds acctB=1, another start for SESSION_A leaves on account-busy.
    let busy_move = run(
        &sandbox,
        &[
            "run",
            "check",
            "claude",
            "--session",
            SESSION_A,
            "--allow",
            "acctA=1",
            "--allow",
            "acctB=1",
            "--json",
        ],
    );
    assert_eq!(busy_move.status.code(), Some(0), "{}", printed(&busy_move));
    assert_eq!(json_of(&busy_move)["account"], "acctA");
    assert_eq!(json_of(&busy_move)["reason"], "account-busy");

    assert!(
        run(&sandbox, &["run", "end", "claude", "job-stay"])
            .status
            .success()
    );

    // Leaving on account-not-allowed
    let not_allowed = run(
        &sandbox,
        &[
            "run",
            "check",
            "claude",
            "--session",
            SESSION_A,
            "--allow",
            "acctA",
            "--json",
        ],
    );
    assert_eq!(
        not_allowed.status.code(),
        Some(0),
        "{}",
        printed(&not_allowed)
    );
    assert_eq!(json_of(&not_allowed)["account"], "acctA");
    assert_eq!(json_of(&not_allowed)["reason"], "account-not-allowed");

    // Leaving on account-disabled
    assert!(
        run(&sandbox, &["account", "disable", "claude", "acctB"])
            .status
            .success()
    );
    let disabled = run(
        &sandbox,
        &["run", "check", "claude", "--session", SESSION_A, "--json"],
    );
    assert_eq!(disabled.status.code(), Some(0), "{}", printed(&disabled));
    assert_eq!(json_of(&disabled)["account"], "acctA");
    assert_eq!(json_of(&disabled)["reason"], "account-disabled");
    assert!(
        run(&sandbox, &["account", "enable", "claude", "acctB"])
            .status
            .success()
    );

    // Leaving on account-spent: move does NOT change binding if the new account fails unserved.
    let now = clock::now();
    sandbox.seed("acctB", &[], Some(now + 3_600));
    let failed_move = run(
        &sandbox,
        &[
            "run",
            "start",
            "claude",
            "job-move-fail",
            "--session",
            SESSION_A,
            "--json",
        ],
    );
    assert_eq!(
        failed_move.status.code(),
        Some(0),
        "{}",
        printed(&failed_move)
    );
    assert_eq!(json_of(&failed_move)["account"], "acctA");
    assert_eq!(json_of(&failed_move)["reason"], "account-spent");

    let limit_a = sandbox.temp.join("move-fail.jsonl");
    fs::write(
        &limit_a,
        format!("{}\n", claude_rejected_line(now + 10, Some(SESSION_A))),
    )
    .expect("write limit");
    assert!(
        run(
            &sandbox,
            &[
                "run",
                "end",
                "claude",
                "job-move-fail",
                "--output",
                limit_a.to_str().expect("path"),
            ]
        )
        .status
        .success()
    );
    let sessions = Sessions::new(&sandbox.state, "claude");
    assert_eq!(
        sessions.get(SESSION_A).expect("binding").account,
        AccountId::new("acctB"),
        "failed unserved run must not move session off its home"
    );

    // Now clear acctA's block/window and complete a clean remote move -> local resume follows to acctA!
    sandbox.seed("acctA", &[("five_hour", 0.1, now + 3_600)], Some(now - 10));
    let moved = run(
        &sandbox,
        &[
            "run",
            "start",
            "claude",
            "job-move-ok",
            "--session",
            SESSION_A,
            "--json",
        ],
    );
    assert_eq!(moved.status.code(), Some(0), "{}", printed(&moved));
    assert_eq!(json_of(&moved)["account"], "acctA");
    assert!(
        run(&sandbox, &["run", "end", "claude", "job-move-ok"])
            .status
            .success()
    );
    assert_eq!(
        sessions.get(SESSION_A).expect("binding").account,
        AccountId::new("acctA")
    );

    // Unblock acctB and prefer acctB -> local resume still stays on acctA!
    sandbox.seed("acctB", &[], Some(now - 10));
    sandbox.prefer("acctB");
    let local_resume = run(
        &sandbox,
        &[
            "claude",
            "-p",
            "hi",
            "--resume",
            SESSION_A,
            "--output-format",
            "stream-json",
            "--verbose",
        ],
    );
    assert_eq!(
        local_resume.status.code(),
        Some(0),
        "{}",
        printed(&local_resume)
    );
    assert!(
        printed(&local_resume).contains("ok from acctA"),
        "{}",
        printed(&local_resume)
    );

    // Leaving on account-lacks-model (Codex)
    let codex = model_sandbox(
        "remote-affinity-model",
        "codex",
        &[("acctA", Some(CODEX_SMALL)), ("acctB", Some(CODEX_LARGE))],
    );
    Sessions::new(&codex.state, "codex")
        .bind(SESSION_B, &AccountId::new("acctA"), clock::now())
        .expect("bind");
    let move_model = run(
        &codex,
        &[
            "run",
            "check",
            "codex",
            "--session",
            SESSION_B,
            "--model",
            "gpt-6.3-astra",
            "--json",
        ],
    );
    assert_eq!(
        move_model.status.code(),
        Some(0),
        "{}",
        printed(&move_model)
    );
    assert_eq!(json_of(&move_model)["account"], "acctB");
    assert_eq!(json_of(&move_model)["reason"], "account-lacks-model");
}

fn start_on_b(session: &str) -> Sandbox {
    let sandbox = prioritized_sandbox(
        "remote-empty-output",
        "claude",
        &["acctA", "acctB"],
        "strategy = 'fill-first'\nprime_idle_windows = false\n",
    );
    let init = run(&sandbox, &["claude", "-p", "hi", "--session-id", SESSION_A]);
    assert!(init.status.success(), "{}", printed(&init));
    assert!(printed(&init).contains("acct=acctA"), "{}", printed(&init));
    let args = [
        "run",
        "start",
        "claude",
        "job",
        "--session",
        session,
        "--allow",
        "acctB",
    ];
    let start = run(&sandbox, &args);
    assert!(start.status.success(), "{}", printed(&start));
    assert_eq!(status_account(&sandbox, "acctB")["active_runs"], 1);
    sandbox
}

fn end_with_empty_file(sandbox: &Sandbox, contents: &str) {
    let path = sandbox.temp.join("output.jsonl");
    fs::write(&path, contents).expect("write output");
    let file = path.to_str().expect("path");
    let args = ["run", "end", "claude", "job", "--output", file, "--json"];
    for retry in [false, true] {
        let end = run(sandbox, &args);
        assert!(end.status.success(), "{}", printed(&end));
        assert_eq!(json_of(&end)["already_ended"], retry);
        assert_eq!(status_account(sandbox, "acctB")["active_runs"], 0);
    }
}

fn check_unanswered_end(session: &str, contents: &str) {
    let sandbox = start_on_b(session);
    let sessions = Sessions::new(&sandbox.state, "claude");
    let before = sessions.get(session);
    assert_eq!(before.is_some(), session == SESSION_A);
    end_with_empty_file(&sandbox, contents);
    let after = sessions.get(session);
    let resume = run(&sandbox, &["claude", "-p", "hi", "--resume", session]);
    let output = printed(&resume);
    assert!(resume.status.success(), "{output}");
    assert!(output.contains("acct=acctA"), "{output}");
    assert_eq!(after, before);
}

#[test]
#[cfg(unix)]
fn an_unsaved_end_does_not_change_the_session_home() {
    use std::os::unix::fs::PermissionsExt;

    for session in [SESSION_A, SESSION_B] {
        for supplied_output in [false, true] {
            let sandbox = start_on_b(session);
            let sessions = Sessions::new(&sandbox.state, "claude");
            let old = sessions.get(session);
            let path = sandbox.temp.join("failed-end-output");
            fs::write(
                &path,
                r#"{"type":"assistant","message":{"content":[{"type":"text","text":"done"}]}}"#,
            )
            .expect("answer");
            let mut args = vec!["run", "end", "claude", "job", "--json"];
            if supplied_output {
                args.extend(["--output", path.to_str().expect("path")]);
            }
            let dir = sessions.runs_dir();
            let permissions = fs::metadata(&dir).expect("run storage").permissions();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).expect("read-only runs");
            let failed = run(&sandbox, &args);
            fs::set_permissions(&dir, permissions).expect("restore run storage");

            assert_eq!(failed.status.code(), Some(1), "{}", printed(&failed));
            assert_eq!(
                sessions.get(session),
                old,
                "output supplied: {supplied_output}"
            );
            assert_eq!(status_account(&sandbox, "acctB")["active_runs"], 1);
            assert_eq!(json_of(&run(&sandbox, &args))["already_ended"], false);
            assert_eq!(json_of(&run(&sandbox, &args))["already_ended"], true);
            assert_eq!(
                sessions
                    .get(session)
                    .expect("ended session")
                    .account
                    .as_str(),
                "acctB"
            );
            assert_eq!(status_account(&sandbox, "acctB")["active_runs"], 0);
        }
    }
}

#[test]
#[cfg(unix)]
fn an_ended_run_retries_the_home_write_without_overwriting_a_newer_binding() {
    use std::os::unix::fs::PermissionsExt;

    for intervening_binding in [false, true] {
        let sandbox = start_on_b(SESSION_A);
        let sessions = Sessions::new(&sandbox.state, "claude");
        let runs = sessions.runs_dir();
        let dir = runs.parent().expect("session storage");
        let permissions = fs::metadata(dir).expect("session storage").permissions();
        let old = sessions.get(SESSION_A);
        let args = ["run", "end", "claude", "job", "--json"];

        fs::set_permissions(dir, fs::Permissions::from_mode(0o500)).expect("read-only sessions");
        let ended = run(&sandbox, &args);
        fs::set_permissions(dir, permissions).expect("restore session storage");
        assert_eq!(json_of(&ended)["already_ended"], false);
        assert_eq!(sessions.get(SESSION_A), old);
        assert_eq!(status_account(&sandbox, "acctB")["active_runs"], 0);

        if intervening_binding {
            sessions
                .bind(SESSION_A, &AccountId::new("acctA"), clock::now())
                .expect("later run");
        }
        assert_eq!(json_of(&run(&sandbox, &args))["already_ended"], true);
        let saved = sessions.get(SESSION_A).expect("session home");
        let expected = if intervening_binding {
            "acctA"
        } else {
            "acctB"
        };
        assert_eq!(saved.account.as_str(), expected);
        assert_eq!(json_of(&run(&sandbox, &args))["already_ended"], true);
        assert_eq!(sessions.get(SESSION_A), Some(saved));
    }
}

#[test]
fn a_late_model_refusal_updates_the_home_written_by_run_end() {
    let sandbox = prioritized_sandbox(
        "remote-end-late-model",
        "codex",
        &["acctA", "acctB"],
        "strategy = 'fill-first'\nprime_idle_windows = false\n",
    );
    let sessions = Sessions::new(&sandbox.state, "codex");
    sessions
        .bind(SESSION_A, &AccountId::new("acctA"), clock::now())
        .expect("original home");
    let start = run_json_with_timeout(
        &sandbox,
        &[
            "run",
            "start",
            "codex",
            "job",
            "--session",
            SESSION_A,
            "--allow",
            "acctB",
        ],
    );
    assert_eq!(start["account"], "acctB");
    assert_eq!(
        run_json_with_timeout(&sandbox, &["run", "end", "codex", "job"])["already_ended"],
        false
    );
    let refusal = r#"{"type":"turn.failed","error":{"message":"The 'gpt-6.3-astra' model is not supported when using Codex with a ChatGPT account."}}"#;
    let record = run_with_stdin(
        &sandbox,
        &["run", "record", "codex", "job", "--json"],
        refusal,
    );
    assert_eq!(json_of(&record)["model_refused"], true);
    let binding = sessions.get(SESSION_A).expect("new home");
    assert_eq!(binding.account.as_str(), "acctB");
    assert_eq!(binding.last_run.model.as_deref(), Some("gpt-6.3-astra"));
}

#[test]
#[cfg(unix)]
fn a_late_model_refusal_is_kept_until_the_home_can_be_written() {
    use std::os::unix::fs::PermissionsExt;

    let sandbox = prioritized_sandbox(
        "remote-end-blocked-model",
        "codex",
        &["acctA", "acctB"],
        "strategy = 'fill-first'\nprime_idle_windows = false\n",
    );
    let sessions = Sessions::new(&sandbox.state, "codex");
    sessions
        .bind(SESSION_A, &AccountId::new("acctA"), clock::now())
        .expect("original home");
    let start = run_json_with_timeout(
        &sandbox,
        &[
            "run",
            "start",
            "codex",
            "job",
            "--session",
            SESSION_A,
            "--allow",
            "acctB",
        ],
    );
    assert_eq!(start["account"], "acctB");
    let old = sessions.get(SESSION_A);
    let runs = sessions.runs_dir();
    let dir = runs.parent().expect("session storage");
    let permissions = fs::metadata(dir).expect("session storage").permissions();
    let args = ["run", "end", "codex", "job"];
    let refusal = r#"{"type":"turn.failed","error":{"message":"The 'gpt-6.3-astra' model is not supported when using Codex with a ChatGPT account."}}"#;

    fs::set_permissions(dir, fs::Permissions::from_mode(0o500)).expect("read-only sessions");
    let ended = run_json_with_timeout(&sandbox, &args);
    let record = run_with_stdin(
        &sandbox,
        &["run", "record", "codex", "job", "--json"],
        refusal,
    );
    let blocked = sessions.get(SESSION_A);
    fs::set_permissions(dir, permissions).expect("restore session storage");
    assert_eq!(ended["already_ended"], false);
    assert_eq!(blocked, old);
    assert_eq!(json_of(&record)["model_refused"], true);

    assert_eq!(
        run_json_with_timeout(&sandbox, &args)["already_ended"],
        true
    );
    let saved = sessions.get(SESSION_A).expect("recovered home");
    assert_eq!(saved.account.as_str(), "acctB");
    assert_eq!(saved.last_run.model.as_deref(), Some("gpt-6.3-astra"));
    assert_eq!(
        run_json_with_timeout(&sandbox, &args)["already_ended"],
        true
    );
    assert_eq!(sessions.get(SESSION_A), Some(saved));
}

#[test]
fn empty_output_keeps_the_previous_session_home() {
    check_unanswered_end(SESSION_A, "");
    check_unanswered_end(SESSION_A, " \t\r\n\n");
}

#[test]
fn empty_output_leaves_a_new_session_unbound() {
    check_unanswered_end(SESSION_B, " \t\r\n\n");
    check_unanswered_end(SESSION_B, "");
}

#[test]
fn empty_output_recorded_before_end_is_still_unanswered() {
    let sandbox = start_on_b(SESSION_B);
    let record = run_with_stdin(&sandbox, &["run", "record", "claude", "job"], "");
    assert!(record.status.success(), "{}", printed(&record));
    let end = run(&sandbox, &["run", "end", "claude", "job"]);
    assert!(end.status.success(), "{}", printed(&end));
    let sessions = Sessions::new(&sandbox.state, "claude");
    assert!(sessions.get(SESSION_B).is_none());
}

fn blocked_record(sandbox: &Sandbox) -> Running {
    let child = sandbox
        .wrapper(&[])
        .args(["run", "record", "claude", "job", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start record");
    let mut record = Running(child);
    record
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(&vec![b' '; 2 * 1024 * 1024])
        .expect("write more than the pipe holds so record has started reading");
    record
}

fn run_json_with_timeout(sandbox: &Sandbox, args: &[&str]) -> Value {
    let mut command = sandbox.wrapper(&[]);
    command.args(args).arg("--json");
    let (lines, status) = Host::start(command).finish();
    assert!(status.success(), "{args:?}: {lines:?}");
    serde_json::from_str(&lines.join("\n")).expect("JSON")
}

#[test]
fn end_during_record_keeps_unanswered_sessions_in_place() {
    for session in [SESSION_A, SESSION_B] {
        let sandbox = start_on_b(session);
        let sessions = Sessions::new(&sandbox.state, "claude");
        let before = sessions.get(session);
        let record = blocked_record(&sandbox);
        let pick = run_json_with_timeout(&sandbox, &["run", "check", "claude", "--allow", "acctA"]);
        assert_eq!(pick["account"], "acctA");
        let end = ["run", "end", "claude", "job"];
        assert_eq!(
            run_json_with_timeout(&sandbox, &end)["already_ended"],
            false
        );
        assert_eq!(sessions.get(session), before);
        assert_eq!(status_account(&sandbox, "acctB")["active_runs"], 0);
        assert!(record.output().status.success());
        assert_eq!(run_json_with_timeout(&sandbox, &end)["already_ended"], true);
        assert_eq!(sessions.get(session), before);
        let resume = run(&sandbox, &["claude", "-p", "hi", "--resume", session]);
        assert!(resume.status.success(), "{}", printed(&resume));
        assert!(
            printed(&resume).contains("acct=acctA"),
            "{}",
            printed(&resume)
        );
    }
}

#[test]
fn recording_after_a_switch_credits_only_the_account_that_produced_the_answer() {
    let answer = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"done"}]}}"#;
    for overlapping in [false, true] {
        let sandbox = start_on_b(SESSION_B);
        let mut old = blocked_record(&sandbox);
        let next = run_json_with_timeout(
            &sandbox,
            &[
                "run", "next", "claude", "job", "--step", "1", "--allow", "acctA",
            ],
        );
        assert_eq!(next["account"], "acctA");
        let new = overlapping.then(|| blocked_record(&sandbox));
        writeln!(old.stdin.as_mut().expect("old stdin"), "\n{answer}").expect("old answer");
        let old = old.output();
        assert!(old.status.success(), "{}", printed(&old));
        let old = json_of(&old);
        assert_eq!(old["account"], "acctB");
        assert_eq!(old["served"], true);

        let sessions = Sessions::new(&sandbox.state, "claude");
        assert!(sessions.get(SESSION_B).is_none());
        if let Some(mut new) = new {
            writeln!(new.stdin.as_mut().expect("new stdin"), "\n{answer}").expect("new answer");
            let new = new.output();
            assert!(new.status.success(), "{}", printed(&new));
            let new = json_of(&new);
            assert_eq!(new["account"], "acctA");
            assert_eq!(new["served"], true);
        }
        let end = run_json_with_timeout(&sandbox, &["run", "end", "claude", "job"]);
        assert_eq!(end["already_ended"], false);
        assert_eq!(
            sessions.get(SESSION_B).expect("account A").account.as_str(),
            "acctA"
        );
    }
}

fn end_after_interrupted_record() -> (Sandbox, Sessions) {
    let sandbox = start_on_b(SESSION_B);
    let mut record = blocked_record(&sandbox);
    record.kill().expect("interrupt record");
    assert!(!record.wait().expect("wait for record").success());
    let sessions = Sessions::new(&sandbox.state, "claude");
    for retry in [false, true] {
        let end = run(&sandbox, &["run", "end", "claude", "job", "--json"]);
        assert_eq!(json_of(&end)["already_ended"], retry);
        assert!(sessions.get(SESSION_B).is_none());
        assert_eq!(status_account(&sandbox, "acctB")["active_runs"], 0);
    }
    (sandbox, sessions)
}

fn record_late_answer(sandbox: &Sandbox) -> Output {
    run_with_stdin(
        sandbox,
        &["run", "record", "claude", "job", "--json"],
        r#"{"type":"assistant","message":{"content":[{"type":"text","text":"done"}]}}"#,
    )
}

#[test]
fn end_after_interrupted_record_allows_a_late_answer() {
    let (sandbox, sessions) = end_after_interrupted_record();
    let retry = record_late_answer(&sandbox);
    assert_eq!(json_of(&retry)["served"], true);
    assert_eq!(
        sessions.get(SESSION_B).expect("answered").account,
        AccountId::new("acctB")
    );
    assert_eq!(status_account(&sandbox, "acctB")["active_runs"], 0);
}

#[cfg(unix)]
fn with_read_only_dir(dir: &std::path::Path, command: impl FnOnce() -> Output) -> Output {
    use std::os::unix::fs::PermissionsExt;

    let permissions = fs::metadata(dir).expect("storage").permissions();
    fs::set_permissions(dir, fs::Permissions::from_mode(0o500)).expect("read-only storage");
    let output = command();
    fs::set_permissions(dir, permissions).expect("restore storage");
    output
}

#[cfg(unix)]
fn check_late_answer_retries(sandbox: &Sandbox, sessions: &Sessions) {
    use std::os::unix::fs::MetadataExt;

    let saved = sessions
        .get(SESSION_B)
        .expect("late answer bound the session");
    assert_eq!(saved.account.as_str(), "acctB");
    assert_eq!(saved.runs, 1);
    let runs = sessions.runs_dir();
    let job: Value =
        serde_json::from_slice(&fs::read(runs.join("job.json")).expect("run")).expect("run JSON");
    assert_eq!(job["served"], true);
    assert!(job["end_home"].is_null());
    let binding = runs
        .parent()
        .expect("sessions")
        .join(format!("{SESSION_B}.json"));
    let inode = || fs::metadata(&binding).expect("binding").ino();
    let original = inode();
    let end = run_json_with_timeout(sandbox, &["run", "end", "claude", "job"]);
    assert_eq!(end["already_ended"], true);
    assert_eq!(inode(), original);
    assert_eq!(json_of(&record_late_answer(sandbox))["served"], true);
    assert_eq!(inode(), original);
    assert_eq!(sessions.get(SESSION_B), Some(saved));
}

#[cfg(unix)]
fn pending_late_answer() -> (Sandbox, Sessions) {
    let (sandbox, sessions) = end_after_interrupted_record();
    let runs = sessions.runs_dir();
    let recorded = with_read_only_dir(runs.parent().expect("sessions"), || {
        record_late_answer(&sandbox)
    });
    assert!(recorded.status.success(), "{}", printed(&recorded));
    assert_eq!(json_of(&recorded)["served"], true);
    assert!(sessions.get(SESSION_B).is_none());
    let job: Value =
        serde_json::from_slice(&fs::read(runs.join("job.json")).expect("run")).expect("run JSON");
    assert_eq!(job["served"], true);
    assert_eq!(job["end_home"]["bind"], true);
    (sandbox, sessions)
}

#[cfg(unix)]
#[test]
fn a_late_answer_is_recovered_once_when_sessions_become_writable() {
    let (sandbox, sessions) = pending_late_answer();
    let end = run_json_with_timeout(&sandbox, &["run", "end", "claude", "job"]);
    assert_eq!(end["already_ended"], true);
    check_late_answer_retries(&sandbox, &sessions);
}

#[cfg(unix)]
#[test]
fn a_late_answer_only_binds_after_the_run_is_saved() {
    let (sandbox, sessions) = end_after_interrupted_record();
    let runs = sessions.runs_dir();
    let job = runs.join("job.json");
    let before = fs::read(&job).expect("unanswered run");
    let failed = with_read_only_dir(&runs, || record_late_answer(&sandbox));
    assert_eq!(failed.status.code(), Some(1), "{}", printed(&failed));
    assert_eq!(fs::read(&job).expect("unchanged run"), before);
    assert!(sessions.get(SESSION_B).is_none());
    let retry = record_late_answer(&sandbox);
    assert!(retry.status.success(), "{}", printed(&retry));
    assert_eq!(json_of(&retry)["served"], true);
    check_late_answer_retries(&sandbox, &sessions);
}

#[cfg(unix)]
#[test]
fn a_late_answer_is_counted_once_if_clearing_the_pending_update_fails() {
    let (sandbox, sessions) = pending_late_answer();
    let runs = sessions.runs_dir();
    let args = ["run", "end", "claude", "job", "--json"];
    // The session write succeeds, but the run still holds the pending update.
    let end = with_read_only_dir(&runs, || run(&sandbox, &args));
    assert_eq!(json_of(&end)["already_ended"], true);
    let saved = sessions.get(SESSION_B).expect("recovered binding");
    assert_eq!(saved.runs, 1);
    assert_eq!(json_of(&record_late_answer(&sandbox))["served"], true);
    assert_eq!(sessions.get(SESSION_B), Some(saved));
    check_late_answer_retries(&sandbox, &sessions);
}

#[cfg(unix)]
#[test]
fn a_pending_late_answer_respects_a_newer_binding() {
    let (sandbox, sessions) = pending_late_answer();
    sessions
        .bind(SESSION_B, &AccountId::new("acctA"), clock::now())
        .expect("later run");
    let newer = sessions.get(SESSION_B).expect("newer binding");
    let end = run_json_with_timeout(&sandbox, &["run", "end", "claude", "job"]);
    assert_eq!(end["already_ended"], true);
    assert_eq!(json_of(&record_late_answer(&sandbox))["served"], true);
    assert_eq!(sessions.get(SESSION_B), Some(newer));
}

#[test]
fn empty_output_preserves_a_previously_recorded_answer() {
    let sandbox = start_on_b(SESSION_A);
    let answer = format!(
        r#"{{"type":"assistant","message":{{"content":[{{"type":"text","text":"done"}}]}},"session_id":"{SESSION_A}"}}"#
    );
    let args = ["run", "record", "claude", "job", "--json"];
    let record = run_with_stdin(&sandbox, &args, &answer);
    assert!(record.status.success(), "{}", printed(&record));
    assert_eq!(json_of(&record)["served"], true);
    end_with_empty_file(&sandbox, "");
    let home = Sessions::new(&sandbox.state, "claude")
        .get(SESSION_A)
        .expect("served on B");
    assert_eq!(home.account, AccountId::new("acctB"));
    assert_eq!(home.moves, 1);
}

#[test]
fn late_record_resolves_ended_run_learns_session_and_end_never_reads_stdin_unasked() {
    let sandbox = prioritized_sandbox(
        "remote-late-record",
        "claude",
        &["acctA", "acctB"],
        "strategy = 'fill-first'\nprime_idle_windows = false\n",
    );
    let start = run(&sandbox, &["run", "start", "claude", "job-late", "--json"]);
    assert_eq!(start.status.code(), Some(0), "{}", printed(&start));
    assert_eq!(json_of(&start)["account"], "acctA");

    // End with stdin held open (never closed) and no `--output`: must exit immediately.
    let mut end_child = sandbox
        .wrapper(&[])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .args(["run", "end", "claude", "job-late", "--json"])
        .spawn()
        .expect("spawn run end");
    let _hold_stdin = end_child.stdin.take();
    let end_out = end_child.wait_with_output().expect("wait run end");
    assert_eq!(end_out.status.code(), Some(0), "{}", printed(&end_out));

    // Late `run record` after `run end` still resolves acctA, learns SESSION_B, and records limit.
    let init_and_limit = format!(
        "{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"{SESSION_B}\"}}\n{}\n",
        claude_rejected_line(clock::now() + 3_600, Some(SESSION_B))
    );
    let rec = run_with_stdin(
        &sandbox,
        &["run", "record", "claude", "job-late", "--json"],
        &init_and_limit,
    );
    assert_eq!(rec.status.code(), Some(0), "{}", printed(&rec));
    let body = json_of(&rec);
    assert_eq!(body["account"], "acctA");
    assert_eq!(body["session"], SESSION_B);
    assert_eq!(body["limited"], true);

    // acctA is now blocked, so a new start avoids it.
    let check = run(&sandbox, &["run", "check", "claude", "--json"]);
    assert_eq!(check.status.code(), Some(0), "{}", printed(&check));
    assert_eq!(json_of(&check)["account"], "acctB");
}

#[test]
fn unended_run_with_new_session_drops_both_counts_on_ttl_and_unserved_failure_leaves_session_unbound()
 {
    let sandbox = prioritized_sandbox(
        "remote-ttl-session",
        "claude",
        &["acctA", "acctB"],
        "strategy = 'fill-first'\nprime_idle_windows = false\n",
    );
    let start = run(
        &sandbox,
        &[
            "run",
            "start",
            "claude",
            "job-ttl-s",
            "--session",
            SESSION_A,
            "--allow",
            "acctA=1",
            "--ttl",
            "3600",
            "--json",
        ],
    );
    assert_eq!(start.status.code(), Some(0), "{}", printed(&start));
    assert_eq!(status_account(&sandbox, "acctA")["sessions"], 1);
    assert_eq!(status_account(&sandbox, "acctA")["active_runs"], 1);

    expire_run(&sandbox, "claude", "job-ttl-s");

    assert_eq!(status_account(&sandbox, "acctA")["sessions"], 0);
    assert_eq!(status_account(&sandbox, "acctA")["active_runs"], 0);
    assert!(
        Sessions::new(&sandbox.state, "claude")
            .get(SESSION_A)
            .is_none()
    );

    // A brand-new session that hits a limit before serving leaves no bogus home binding.
    let start2 = run(
        &sandbox,
        &[
            "run",
            "start",
            "claude",
            "job-unserved",
            "--session",
            SESSION_B,
            "--json",
        ],
    );
    assert_eq!(start2.status.code(), Some(0), "{}", printed(&start2));
    assert_eq!(json_of(&start2)["account"], "acctA");
    let limit_file = sandbox.temp.join("unserved-limit.jsonl");
    fs::write(
        &limit_file,
        format!(
            "{}\n",
            claude_rejected_line(clock::now() + 3_600, Some(SESSION_B))
        ),
    )
    .expect("write");
    let end2 = run(
        &sandbox,
        &[
            "run",
            "end",
            "claude",
            "job-unserved",
            "--output",
            limit_file.to_str().expect("path"),
            "--json",
        ],
    );
    assert_eq!(end2.status.code(), Some(0), "{}", printed(&end2));
    assert!(
        Sessions::new(&sandbox.state, "claude")
            .get(SESSION_B)
            .is_none()
    );
}

#[test]
fn concurrent_next_step_retries_with_output_never_poison_the_new_account() {
    let sandbox = prioritized_sandbox(
        "remote-next-race",
        "claude",
        &["acctA", "acctB"],
        "strategy = 'fill-first'\nprime_idle_windows = false\n",
    );
    let start = run(&sandbox, &["run", "start", "claude", "job-nr", "--json"]);
    assert_eq!(start.status.code(), Some(0), "{}", printed(&start));
    assert_eq!(json_of(&start)["account"], "acctA");

    let limit_a = sandbox.temp.join("race-limit-a.jsonl");
    fs::write(
        &limit_a,
        format!("{}\n", claude_rejected_line(clock::now() + 3_600, None)),
    )
    .expect("write");
    let limit_path = limit_a.to_str().expect("path").to_owned();

    let gate = Barrier::new(4);
    let raced: Vec<Value> = thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let gate = &gate;
                let sandbox = &sandbox;
                let limit_path = &limit_path;
                scope.spawn(move || {
                    gate.wait();
                    let out = run(
                        sandbox,
                        &[
                            "run", "next", "claude", "job-nr", "--step", "1", "--output",
                            limit_path, "--json",
                        ],
                    );
                    assert_eq!(out.status.code(), Some(0), "{}", printed(&out));
                    json_of(&out)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("join"))
            .collect()
    });
    assert!(raced.iter().all(|v| v["account"] == "acctB"));
    assert_eq!(raced.iter().filter(|v| v["reused"] == false).count(), 1);
    assert_eq!(raced.iter().filter(|v| v["reused"] == true).count(), 3);

    // acctA must be blocked, and acctB must NOT have been poisoned by a racing retry.
    assert!(
        sandbox
            .store()
            .load(&AccountId::new("acctA"))
            .blocked_until
            .is_some()
    );
    assert!(
        sandbox
            .store()
            .load(&AccountId::new("acctB"))
            .blocked_until
            .is_none()
    );
}

/// The caller gets an account's name and folder. What lies in that folder, and what the CLI of the run said, stays out of
/// every answer and out of the state, also when the CLI printed it.
#[test]
fn no_run_command_prints_or_keeps_a_sign_in() {
    keeps_quiet("remote-secret-text", None);
    keeps_quiet("remote-secret-json", Some("--json"));
}

fn keeps_quiet(name: &str, json: Option<&str>) {
    const SECRET: &str = "planted-sign-in-7c1f0b";
    let sandbox = prioritized_sandbox(
        name,
        "claude",
        &["acctA", "acctB"],
        "strategy = 'fill-first'\nprime_idle_windows = false\n",
    );
    for account in ["acctA", "acctB"] {
        fs::write(sandbox.home_of(account).join("sign-in"), SECRET).expect("plant");
    }
    let said = |refusal: String| {
        format!(
            "{SECRET}\n{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"{SESSION_A}\",\"apiKeySource\":\"{SECRET}\"}}\n\
             {{\"type\":\"assistant\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"{SECRET}\"}}]}},\"session_id\":\"{SESSION_A}\"}}\n{refusal}\n"
        )
    };
    let limited = said(claude_rejected_line(clock::now() + 3_600, Some(SESSION_A)));
    let plain = said(String::new());

    let mut shown = String::new();
    for (command, input, code) in [
        (vec!["check", "claude"], "", 0),
        (vec!["start", "claude", "job"], "", 0),
        (vec!["start", "claude", "job"], "", 0),
        (vec!["record", "claude", "job"], &plain, 0),
        (vec!["record", "claude", "job"], &limited, 0),
        (vec!["next", "claude", "job"], "", 0),
        (vec!["next", "claude", "job"], "", 75),
        (vec!["end", "claude", "job"], "", 0),
        (vec!["end", "claude", "job"], "", 0),
    ] {
        let args: Vec<&str> = ["run"].into_iter().chain(command).chain(json).collect();
        let out = run_with_stdin(&sandbox, &args, input);
        assert_eq!(out.status.code(), Some(code), "{args:?}: {}", printed(&out));
        shown.push_str(&printed(&out));
    }
    assert!(
        shown.contains("acctA") && shown.contains("acctB"),
        "{shown}"
    );
    assert!(!shown.contains(SECRET), "{shown}");

    let mut folders = vec![sandbox.state.clone()];
    let mut files = 0;
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).expect("state") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                folders.push(path);
            } else {
                files += 1;
                let bytes = fs::read(&path).expect("state file");
                assert!(
                    !String::from_utf8_lossy(&bytes).contains(SECRET),
                    "{}",
                    path.display()
                );
            }
        }
    }
    assert!(files > 2, "{files}");
}

#[test]
fn single_account_remote_pick_checks_codex_model_availability() {
    let sandbox = model_sandbox(
        "remote-single-codex-model",
        "codex",
        &[("acctA", Some(CODEX_SMALL))],
    );
    let check_missing = run(
        &sandbox,
        &[
            "run",
            "check",
            "codex",
            "--model",
            "gpt-6.3-astra",
            "--json",
        ],
    );
    assert_eq!(
        check_missing.status.code(),
        Some(75),
        "{}",
        printed(&check_missing)
    );
    let body = json_of(&check_missing);
    assert_eq!(body["available"], false);
    assert_eq!(body["reason"], "no-account-has-model");

    let start_missing = run(
        &sandbox,
        &[
            "run",
            "start",
            "codex",
            "job-single-cx-missing",
            "--model",
            "gpt-6.3-astra",
            "--json",
        ],
    );
    assert_eq!(
        start_missing.status.code(),
        Some(75),
        "{}",
        printed(&start_missing)
    );
    assert_eq!(json_of(&start_missing)["reason"], "no-account-has-model");

    let check_ok = run(
        &sandbox,
        &["run", "check", "codex", "--model", "gpt-6-luna", "--json"],
    );
    assert_eq!(check_ok.status.code(), Some(0), "{}", printed(&check_ok));
    assert_eq!(json_of(&check_ok)["account"], "acctA");

    let start_ok = run(
        &sandbox,
        &[
            "run",
            "start",
            "codex",
            "job-single-cx-ok",
            "--model",
            "gpt-6-luna",
            "--json",
        ],
    );
    assert_eq!(start_ok.status.code(), Some(0), "{}", printed(&start_ok));
    assert_eq!(json_of(&start_ok)["account"], "acctA");
}

#[cfg(target_os = "linux")]
#[test]
fn single_account_remote_pick_checks_antigravity_model_availability() {
    let sandbox = model_sandbox(
        "remote-single-agy-model",
        "antigravity",
        &[("acctA", Some(AGY_SMALL))],
    );
    let check_missing = run(
        &sandbox,
        &[
            "run",
            "check",
            "agy",
            "--model",
            "gemini-4-neon-low",
            "--json",
        ],
    );
    assert_eq!(
        check_missing.status.code(),
        Some(75),
        "{}",
        printed(&check_missing)
    );
    let body = json_of(&check_missing);
    assert_eq!(body["available"], false);
    assert_eq!(body["reason"], "no-account-has-model");

    let start_missing = run(
        &sandbox,
        &[
            "run",
            "start",
            "agy",
            "job-single-ag-missing",
            "--model",
            "gemini-4-neon-low",
            "--json",
        ],
    );
    assert_eq!(
        start_missing.status.code(),
        Some(75),
        "{}",
        printed(&start_missing)
    );
    assert_eq!(json_of(&start_missing)["reason"], "no-account-has-model");

    let check_ok = run(
        &sandbox,
        &[
            "run",
            "check",
            "agy",
            "--model",
            "gemini-helium-low",
            "--json",
        ],
    );
    assert_eq!(check_ok.status.code(), Some(0), "{}", printed(&check_ok));
    assert_eq!(json_of(&check_ok)["account"], "acctA");

    let start_ok = run(
        &sandbox,
        &[
            "run",
            "start",
            "agy",
            "job-single-ag-ok",
            "--model",
            "gemini-helium-low",
            "--json",
        ],
    );
    assert_eq!(start_ok.status.code(), Some(0), "{}", printed(&start_ok));
    assert_eq!(json_of(&start_ok)["account"], "acctA");
}

#[test]
fn failed_unserved_outputs_preserve_bindings_and_record_doubt() {
    // 1. Codex 401 `turn.failed` (Signal::Unauthenticated) on a moved session records doubt and preserves acctB binding.
    let codex = prioritized_sandbox(
        "remote-codex-unauth-binding",
        "codex",
        &["acctA", "acctB"],
        "strategy = 'fill-first'\nprime_idle_windows = false\n",
    );
    let now = clock::now();
    Sessions::new(&codex.state, "codex")
        .bind(SESSION_A, &AccountId::new("acctB"), now)
        .expect("bind");
    codex.seed("acctB", &[], Some(now + 3_600));
    let start_cx = run(
        &codex,
        &[
            "run",
            "start",
            "codex",
            "job-cx-401",
            "--session",
            SESSION_A,
            "--json",
        ],
    );
    assert_eq!(start_cx.status.code(), Some(0), "{}", printed(&start_cx));
    assert_eq!(json_of(&start_cx)["account"], "acctA");

    let unauth_file = codex.temp.join("codex-401.jsonl");
    fs::write(
        &unauth_file,
        "{\"type\":\"turn.failed\",\"error\":{\"message\":\"unexpected status 401 Unauthorized: Missing bearer or basic authentication in header\"}}\n",
    )
    .expect("write 401");
    let end_cx = run(
        &codex,
        &[
            "run",
            "end",
            "codex",
            "job-cx-401",
            "--output",
            unauth_file.to_str().expect("path"),
            "--json",
        ],
    );
    assert_eq!(end_cx.status.code(), Some(0), "{}", printed(&end_cx));

    let usage_a = codex.store().load(&AccountId::new("acctA"));
    assert!(usage_a.doubted_at.is_some(), "401 must record doubt");
    assert_eq!(usage_a.updated_at, 0, "doubt must expire updated_at");
    let binding_cx = Sessions::new(&codex.state, "codex")
        .get(SESSION_A)
        .expect("binding preserved");
    assert_eq!(binding_cx.account, AccountId::new("acctB"));
    assert_eq!(binding_cx.moves, 0);

    // 2. Codex ModelRefused on a brand-new session leaves it unbound.
    let start_ref = run(
        &codex,
        &[
            "run",
            "start",
            "codex",
            "job-cx-ref-new",
            "--session",
            SESSION_B,
            "--model",
            "gpt-6.3-astra",
            "--json",
        ],
    );
    assert_eq!(start_ref.status.code(), Some(0), "{}", printed(&start_ref));
    let ref_file = codex.temp.join("codex-refuse.jsonl");
    fs::write(
        &ref_file,
        "{\"type\":\"turn.failed\",\"error\":{\"message\":\"The 'gpt-6.3-astra' model is not supported when using Codex with a ChatGPT account.\"}}\n",
    )
    .expect("write refuse");
    let end_ref = run(
        &codex,
        &[
            "run",
            "end",
            "codex",
            "job-cx-ref-new",
            "--output",
            ref_file.to_str().expect("path"),
            "--json",
        ],
    );
    assert_eq!(end_ref.status.code(), Some(0), "{}", printed(&end_ref));
    assert!(
        Sessions::new(&codex.state, "codex")
            .get(SESSION_B)
            .is_none(),
        "brand-new unserved session refused for model must stay unbound"
    );

    // 3. Claude result_limit.json (is_error: true, 429) on a moved session preserves prior binding;
    // a served turn on acctA then moves it cleanly.
    let claude = prioritized_sandbox(
        "remote-claude-result-error-binding",
        "claude",
        &["acctA", "acctB"],
        "strategy = 'fill-first'\nprime_idle_windows = false\n",
    );
    Sessions::new(&claude.state, "claude")
        .bind(SESSION_A, &AccountId::new("acctB"), now)
        .expect("bind");
    claude.seed("acctB", &[], Some(now + 3_600));
    let start_cl = run(
        &claude,
        &[
            "run",
            "start",
            "claude",
            "job-cl-err",
            "--session",
            SESSION_A,
            "--json",
        ],
    );
    assert_eq!(start_cl.status.code(), Some(0), "{}", printed(&start_cl));
    assert_eq!(json_of(&start_cl)["account"], "acctA");

    let err_file = claude.temp.join("claude-result-limit.json");
    fs::write(&err_file, include_str!("../fixtures/result_limit.json")).expect("write fixture");
    let end_cl = run(
        &claude,
        &[
            "run",
            "end",
            "claude",
            "job-cl-err",
            "--output",
            err_file.to_str().expect("path"),
            "--json",
        ],
    );
    assert_eq!(end_cl.status.code(), Some(0), "{}", printed(&end_cl));
    let binding_cl = Sessions::new(&claude.state, "claude")
        .get(SESSION_A)
        .expect("binding preserved");
    assert_eq!(binding_cl.account, AccountId::new("acctB"));
    assert_eq!(binding_cl.moves, 0);

    // Positive pair: a served output on acctA DOES move SESSION_A to acctA.
    let start_ok = run(
        &claude,
        &[
            "run",
            "start",
            "claude",
            "job-cl-ok",
            "--session",
            SESSION_A,
            "--json",
        ],
    );
    assert_eq!(start_ok.status.code(), Some(0), "{}", printed(&start_ok));
    let served_file = claude.temp.join("claude-served.jsonl");
    fs::write(
        &served_file,
        format!(
            "{{\"type\":\"assistant\",\"message\":{{\"model\":\"claude-opus\",\"content\":[{{\"type\":\"text\",\"text\":\"done\"}}]}},\"session_id\":\"{SESSION_A}\"}}\n"
        ),
    )
    .expect("write served");
    let end_ok = run(
        &claude,
        &[
            "run",
            "end",
            "claude",
            "job-cl-ok",
            "--output",
            served_file.to_str().expect("path"),
            "--json",
        ],
    );
    assert_eq!(end_ok.status.code(), Some(0), "{}", printed(&end_ok));
    let binding_moved = Sessions::new(&claude.state, "claude")
        .get(SESSION_A)
        .expect("binding moved");
    assert_eq!(binding_moved.account, AccountId::new("acctA"));
    assert_eq!(binding_moved.moves, 1);
}

#[cfg(target_os = "linux")]
#[test]
fn antigravity_unauthenticated_output_records_doubt_and_leaves_session_unbound() {
    let agy = prioritized_sandbox(
        "remote-agy-unauth-binding",
        "antigravity",
        &["acctA", "acctB"],
        "strategy = 'fill-first'\nprime_idle_windows = false\n",
    );
    let start = run(
        &agy,
        &[
            "run",
            "start",
            "agy",
            "job-ag-auth",
            "--session",
            SESSION_A,
            "--json",
        ],
    );
    assert_eq!(start.status.code(), Some(0), "{}", printed(&start));
    assert_eq!(json_of(&start)["account"], "acctA");

    let auth_file = agy.temp.join("agy-auth-fail.json");
    fs::write(
        &auth_file,
        format!(
            "{{\"event\":\"result\",\"result\":{{\"conversation_id\":\"{SESSION_A}\",\"status\":\"ERROR\",\"error\":\"authentication failed or timed out\"}}}}\n"
        ),
    )
    .expect("write auth fail");
    let end = run(
        &agy,
        &[
            "run",
            "end",
            "agy",
            "job-ag-auth",
            "--output",
            auth_file.to_str().expect("path"),
            "--json",
        ],
    );
    assert_eq!(end.status.code(), Some(0), "{}", printed(&end));

    let usage_a = agy.store().load(&AccountId::new("acctA"));
    assert!(usage_a.doubted_at.is_some(), "auth error must record doubt");
    assert_eq!(usage_a.updated_at, 0, "doubt must expire updated_at");
    assert!(
        Sessions::new(&agy.state, "antigravity")
            .get(SESSION_A)
            .is_none(),
        "unauthenticated new session must stay unbound"
    );
}

#[test]
fn codex_remote_resume_without_model_uses_last_run_model_like_local_launch() {
    let sandbox = prioritized_sandbox(
        "remote-codex-resume-last-model",
        "codex",
        &["acctA", "acctB"],
        "strategy = 'fill-first'\nprime_idle_windows = false\n",
    );
    let now = clock::now();
    // Bind SESSION_A to acctA, then record a refusal of gpt-6.3-astra on acctA so binding.last_run.model is set.
    Sessions::new(&sandbox.state, "codex")
        .bind(SESSION_A, &AccountId::new("acctA"), now)
        .expect("bind");
    let start_ref = run(
        &sandbox,
        &[
            "run",
            "start",
            "codex",
            "job-refuse-model",
            "--session",
            SESSION_A,
            "--model",
            "gpt-6.3-astra",
            "--json",
        ],
    );
    assert_eq!(start_ref.status.code(), Some(0), "{}", printed(&start_ref));
    assert_eq!(json_of(&start_ref)["account"], "acctA");

    let refuse_file = sandbox.temp.join("refuse-astra.jsonl");
    fs::write(
        &refuse_file,
        "{\"type\":\"turn.failed\",\"error\":{\"message\":\"The 'gpt-6.3-astra' model is not supported when using Codex with a ChatGPT account.\"}}\n",
    )
    .expect("write refusal");
    let end_ref = run(
        &sandbox,
        &[
            "run",
            "end",
            "codex",
            "job-refuse-model",
            "--output",
            refuse_file.to_str().expect("path"),
            "--json",
        ],
    );
    assert_eq!(end_ref.status.code(), Some(0), "{}", printed(&end_ref));

    // Confirm binding stayed on acctA with last_run.model = gpt-6.3-astra.
    let binding = Sessions::new(&sandbox.state, "codex")
        .get(SESSION_A)
        .expect("binding");
    assert_eq!(binding.account, AccountId::new("acctA"));
    assert_eq!(binding.last_run.model.as_deref(), Some("gpt-6.3-astra"));

    // Remote check WITHOUT --model must switch to acctB (account-lacks-model), matching local resume.
    let check = run(
        &sandbox,
        &["run", "check", "codex", "--session", SESSION_A, "--json"],
    );
    assert_eq!(check.status.code(), Some(0), "{}", printed(&check));
    let check_json = json_of(&check);
    assert_eq!(check_json["account"], "acctB");
    assert_eq!(check_json["reason"], "account-lacks-model");

    // Remote start WITHOUT --model must also switch to acctB and remain idempotent on retry.
    let start_resume = run(
        &sandbox,
        &[
            "run",
            "start",
            "codex",
            "job-resume-nomodel",
            "--session",
            SESSION_A,
            "--json",
        ],
    );
    assert_eq!(
        start_resume.status.code(),
        Some(0),
        "{}",
        printed(&start_resume)
    );
    let start_json = json_of(&start_resume);
    assert_eq!(start_json["account"], "acctB");
    assert_eq!(start_json["reason"], "account-lacks-model");
    assert_eq!(start_json["reused"], false);

    let start_retry = run(
        &sandbox,
        &[
            "run",
            "start",
            "codex",
            "job-resume-nomodel",
            "--session",
            SESSION_A,
            "--json",
        ],
    );
    assert_eq!(
        start_retry.status.code(),
        Some(0),
        "{}",
        printed(&start_retry)
    );
    assert_eq!(json_of(&start_retry)["account"], "acctB");
    assert_eq!(json_of(&start_retry)["reused"], true);

    // Local `codex exec --json resume SESSION_A` (without -m) picks the same account (acctB).
    let local_resume = run(&sandbox, &["codex", "exec", "--json", "resume", SESSION_A]);
    assert_eq!(
        local_resume.status.code(),
        Some(0),
        "{}",
        printed(&local_resume)
    );
    assert!(
        printed(&local_resume).contains("ok from acctB"),
        "{}",
        printed(&local_resume)
    );
}

#[test]
fn cordoned_session_home_at_allow_cap_reports_all_busy_with_free_at() {
    let sandbox = Sandbox::for_cli("remote-cordon-busy", "claude");
    sandbox.write_config(&["acctA"]);
    let mut config = fs::read_to_string(&sandbox.config).expect("config");
    config.push_str(
        "strategy = 'fill-first'\nprime_idle_windows = false\n[claude.accounts.acctA]\ncordon = true\n",
    );
    sandbox.write_raw_config(&config);

    let now = clock::now();
    let sessions = Sessions::new(&sandbox.state, "claude");
    sessions
        .bind(SESSION_A, &AccountId::new("acctA"), now)
        .expect("bind A");
    sessions
        .bind(SESSION_B, &AccountId::new("acctA"), now)
        .expect("bind B");

    // Hold the single allowed place on cordoned acctA with SESSION_B.
    let hold = run(
        &sandbox,
        &[
            "run",
            "start",
            "claude",
            "job-cordon-hold",
            "--session",
            SESSION_B,
            "--allow",
            "acctA=1",
            "--ttl",
            "3600",
            "--json",
        ],
    );
    assert_eq!(hold.status.code(), Some(0), "{}", printed(&hold));
    let hold_json = json_of(&hold);
    assert_eq!(hold_json["account"], "acctA");
    assert_eq!(hold_json["reason"], "stay");
    let expected_free_at = hold_json["expires_at"].clone();

    // Another bound session on cordoned acctA must see all-busy + hold's expiry, not all-disabled.
    let check_bound = run(
        &sandbox,
        &[
            "run",
            "check",
            "claude",
            "--session",
            SESSION_A,
            "--allow",
            "acctA=1",
            "--json",
        ],
    );
    assert_eq!(
        check_bound.status.code(),
        Some(75),
        "{}",
        printed(&check_bound)
    );
    let bound_json = json_of(&check_bound);
    assert_eq!(bound_json["available"], false);
    assert_eq!(bound_json["reason"], "all-busy");
    assert_eq!(bound_json["free_at"], expected_free_at);

    let start_bound = run(
        &sandbox,
        &[
            "run",
            "start",
            "claude",
            "job-cordon-wait",
            "--session",
            SESSION_A,
            "--allow",
            "acctA=1",
            "--json",
        ],
    );
    assert_eq!(
        start_bound.status.code(),
        Some(75),
        "{}",
        printed(&start_bound)
    );
    let start_json = json_of(&start_bound);
    assert_eq!(start_json["reason"], "all-busy");
    assert_eq!(start_json["free_at"], expected_free_at);

    // Negative pair: a brand-new session still cannot use cordoned acctA (all-disabled, free_at: null).
    let check_new = run(
        &sandbox,
        &["run", "check", "claude", "--allow", "acctA=1", "--json"],
    );
    assert_eq!(check_new.status.code(), Some(75), "{}", printed(&check_new));
    let new_json = json_of(&check_new);
    assert_eq!(new_json["reason"], "all-disabled");
    assert!(new_json["free_at"].is_null());
}
