//! Account selection, lifecycle tracking, and CLI output ingestion for remote runs (such as GitHub agents).
//!
//! Each remote run gets its own JSON record in `<state>/<cli>-sessions/runs/<run-id>.json`, replaced atomically by
//! rename under `<state>/<cli>-sessions/.pick.lock`. Active runs (`ended_at.is_none() && now < expires_at`) count toward
//! per-account concurrency caps (`--allow <account>=<places>`) and `status`. Ended or expired records stay for
//! [`RETENTION_SECONDS`] so late `run record` and repeated `run end` calls still resolve the run's account.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::adapter::{Adapter, Signal};
use crate::clock;
use crate::config::{self, Account, CliSetup};
use crate::launch;
use crate::observe;
use crate::paths::Paths;
use crate::rank::{self, Access, Candidate, NextReason};
use crate::refresh;
use crate::sessions::{self, Binding, RunId, Sessions};
use crate::store::{Store, WeekSource};
use crate::usage::AccountId;

pub const DEFAULT_TTL_SECONDS: i64 = 3_600;
pub const MAX_TTL_SECONDS: i64 = 86_400;
pub const RETENTION_SECONDS: i64 = 86_400;
pub const EXIT_UNAVAILABLE: i32 = 75;

/// A validated remote run identifier. Safe as a single file name component.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RemoteRunId(String);

impl RemoteRunId {
    pub fn parse(value: &str) -> Result<Self, String> {
        if value.is_empty() || value.len() > 128 {
            return Err("run id must be 1 to 128 characters".to_owned());
        }
        if value.starts_with('.') {
            return Err("run id must not start with `.`".to_owned());
        }
        if !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err("run id may use only ASCII letters, digits, `.`, `_` and `-`".to_owned());
        }
        Ok(Self(value.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for RemoteRunId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// One `--allow <account>[=<places>]` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowSpec {
    pub account: AccountId,
    /// `None` means no per-account concurrency cap. `Some(0)` means ineligible (0 free places).
    pub max_active: Option<u32>,
}

impl AllowSpec {
    pub fn parse(value: &str) -> Result<Self, String> {
        let (name, cap) = match value.split_once('=') {
            Some((name, places)) => {
                let places = places
                    .parse::<u32>()
                    .map_err(|_| format!("invalid --allow places `{places}` in `{value}`"))?;
                (name, Some(places))
            }
            None => (value, None),
        };
        if name.is_empty() {
            return Err(format!("invalid --allow `{value}`: empty account name"));
        }
        Ok(Self {
            account: AccountId::new(name),
            max_active: cap,
        })
    }
}

/// CLI subcommands under `harness-switch run`.
#[derive(Debug, PartialEq, Eq)]
pub enum RemoteCommand {
    Check {
        cli: String,
        model: Option<String>,
        session: Option<String>,
        allow: Vec<AllowSpec>,
        json: bool,
    },
    Start {
        cli: String,
        run_id: RemoteRunId,
        model: Option<String>,
        session: Option<String>,
        allow: Vec<AllowSpec>,
        ttl: i64,
        json: bool,
    },
    Next {
        cli: String,
        run_id: RemoteRunId,
        step: Option<u32>,
        output: Option<String>,
        /// `None` means `--model` was omitted (keep the run's model); `Some(m)` overrides it.
        model: Option<Option<String>>,
        session: Option<String>,
        allow: Vec<AllowSpec>,
        ttl: Option<i64>,
        json: bool,
    },
    Record {
        cli: String,
        run_id: RemoteRunId,
        output: Option<String>,
        json: bool,
    },
    End {
        cli: String,
        run_id: RemoteRunId,
        output: Option<String>,
        json: bool,
    },
}

/// On-disk state for one remote run in `<state>/<cli>-sessions/runs/<run-id>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRecord {
    pub run_id: String,
    pub account: AccountId,
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_model: Option<String>,
    pub session: Option<String>,
    pub reason: String,
    pub started_at: i64,
    pub expires_at: i64,
    pub ended_at: Option<i64>,
    pub moves: u32,
    pub tried: Vec<AccountId>,
    pub served: bool,
    pub failed: bool,
    #[serde(default)]
    pub output_recorded: bool,
    pub home_before: Option<Binding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    end_home: Option<EndHome>,
    /// Once the ended run has been counted, late output can still change its refusal note.
    #[serde(default)]
    home_counted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct EndHome {
    before: Option<Binding>,
    refused_model: Option<String>,
    #[serde(default)]
    bind: Option<bool>,
    #[serde(default)]
    run: RunId,
}

impl EndHome {
    fn should_bind(&self) -> bool {
        self.bind.unwrap_or(self.refused_model.is_none())
    }
}

impl RunRecord {
    fn queue_late_home(&mut self, served: bool, refused_model: Option<String>) {
        let bind = served && !self.home_counted;
        if !bind && refused_model.is_none() {
            return;
        }
        // Keep the original snapshot and run id across retries, even if the previous
        // write succeeded and only its acknowledgement failed.
        if let Some(end) = &mut self.end_home {
            end.bind = Some(end.should_bind() || bind);
            end.refused_model = refused_model;
        } else {
            self.end_home = Some(EndHome {
                before: self.home_before.clone(),
                refused_model,
                bind: Some(bind),
                run: RunId::new(),
            });
        }
    }

    pub fn effective_model(&self) -> Option<&str> {
        self.resolved_model.as_deref().or(self.model.as_deref())
    }

    pub fn is_active(&self, now: i64) -> bool {
        self.ended_at.is_none() && now < self.expires_at
    }

    pub fn is_expired_retention(&self, now: i64) -> bool {
        !self.is_active(now) && now - self.ended_at.unwrap_or(self.expires_at) >= RETENTION_SECONDS
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Unavailable {
    reason: &'static str,
    free_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PickedAccount {
    index: usize,
    reason: &'static str,
    primes: bool,
}

#[derive(Debug, Serialize)]
struct CheckAvailableJson<'a> {
    available: bool,
    cli: &'static str,
    account: &'a str,
    home: String,
    reason: &'a str,
}

#[derive(Debug, Serialize)]
struct CheckUnavailableJson {
    available: bool,
    cli: &'static str,
    account: Option<&'static str>,
    home: Option<&'static str>,
    reason: &'static str,
    free_at: Option<String>,
}

#[derive(Debug, Serialize)]
struct StartAvailableJson<'a> {
    available: bool,
    cli: &'static str,
    run_id: &'a str,
    account: &'a str,
    home: String,
    reason: &'a str,
    moves: u32,
    expires_at: String,
    reused: bool,
}

#[derive(Debug, Serialize)]
struct NextAvailableJson<'a> {
    available: bool,
    cli: &'static str,
    run_id: &'a str,
    account: &'a str,
    previous_account: Option<&'a str>,
    home: String,
    reason: &'a str,
    moves: u32,
    expires_at: String,
    reused: bool,
}

#[derive(Debug, Serialize)]
struct RunUnavailableJson<'a> {
    available: bool,
    cli: &'static str,
    run_id: &'a str,
    account: Option<&'static str>,
    home: Option<&'static str>,
    reason: &'static str,
    free_at: Option<String>,
}

#[derive(Debug, Default, Serialize)]
struct RecordJson {
    cli: &'static str,
    run_id: String,
    account: String,
    session: Option<String>,
    signals: u32,
    served: bool,
    limited: bool,
    signed_out: bool,
    disabled: bool,
    model_refused: bool,
}

#[derive(Debug, Serialize)]
struct EndJson<'a> {
    cli: &'static str,
    run_id: &'a str,
    account: &'a str,
    session: Option<&'a str>,
    ended_at: String,
    already_ended: bool,
}

fn fail(message: impl std::fmt::Display, code: i32) -> i32 {
    eprintln!("harness-switch: {message}");
    code
}

fn print_json(value: &impl Serialize) {
    if let Ok(text) = serde_json::to_string(value) {
        println!("{text}");
    }
}

fn run_path(sessions: &Sessions, run_id: &str) -> PathBuf {
    sessions.runs_dir().join(format!("{run_id}.json"))
}

pub(crate) fn load_run(sessions: &Sessions, run_id: &str) -> Option<RunRecord> {
    let bytes = fs::read(run_path(sessions, run_id)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn save_run(sessions: &Sessions, record: &RunRecord) -> io::Result<()> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = sessions.runs_dir();
    fs::create_dir_all(&dir)?;
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let temp = dir.join(format!(
        ".{}.{}.{seq}.tmp",
        record.run_id,
        std::process::id()
    ));
    let target = dir.join(format!("{}.json", record.run_id));
    fs::write(&temp, serde_json::to_vec(record).map_err(io::Error::other)?)?;
    fs::rename(&temp, &target).inspect_err(|_| {
        let _ = fs::remove_file(&temp);
    })
}

pub(crate) fn load_all_runs(sessions: &Sessions) -> Vec<(PathBuf, RunRecord)> {
    let Ok(entries) = fs::read_dir(sessions.runs_dir()) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| !name.starts_with('.'))
                && path.extension().is_some_and(|ext| ext == "json")
        })
        .filter_map(|path| {
            let record = serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
            Some((path, record))
        })
        .collect()
}

pub(crate) fn active_run_records(sessions: &Sessions, now: i64) -> Vec<RunRecord> {
    load_all_runs(sessions)
        .into_iter()
        .map(|(_, record)| record)
        .filter(|record| record.is_active(now))
        .collect()
}

fn sweep_old_runs(sessions: &Sessions, now: i64) {
    for (path, record) in load_all_runs(sessions) {
        if record.is_expired_retention(now) {
            let _ = fs::remove_file(path);
        }
    }
}

fn active_run_counts(runs: &[RunRecord], exclude_run_id: Option<&str>) -> BTreeMap<AccountId, u32> {
    let mut counts = BTreeMap::new();
    for run in runs {
        if exclude_run_id == Some(run.run_id.as_str()) {
            continue;
        }
        *counts.entry(run.account.clone()).or_insert(0) += 1;
    }
    counts
}

fn soonest_active_expiry(
    runs: &[RunRecord],
    accounts: &[AccountId],
    exclude_run_id: Option<&str>,
) -> Option<i64> {
    runs.iter()
        .filter(|run| exclude_run_id != Some(run.run_id.as_str()))
        .filter(|run| accounts.contains(&run.account))
        .map(|run| run.expires_at)
        .min()
}

/// `None` = not allowed; `Some(None)` = allowed uncapped; `Some(Some(n))` = allowed with cap `n`.
fn allowed_cap(id: &AccountId, allow: &[AllowSpec]) -> Option<Option<u32>> {
    if allow.is_empty() {
        return Some(None);
    }
    allow
        .iter()
        .find(|spec| &spec.account == id)
        .map(|spec| spec.max_active)
}

fn is_allowed(id: &AccountId, allow: &[AllowSpec]) -> bool {
    matches!(allowed_cap(id, allow), Some(None) | Some(Some(1..)))
}

fn is_busy(id: &AccountId, allow: &[AllowSpec], active_runs: &BTreeMap<AccountId, u32>) -> bool {
    matches!(
        allowed_cap(id, allow),
        Some(Some(cap)) if active_runs.get(id).copied().unwrap_or(0) >= cap
    )
}

fn build_exclude(
    cands: &[Candidate<'_>],
    access: &[Access],
    allow: &[AllowSpec],
    active_runs: &BTreeMap<AccountId, u32>,
    already_tried: &[AccountId],
) -> Vec<AccountId> {
    cands
        .iter()
        .enumerate()
        .filter(|&(index, cand)| {
            !is_allowed(cand.id, allow)
                || is_busy(cand.id, allow, active_runs)
                || access[index] == Access::Lacks
                || already_tried.contains(cand.id)
        })
        .map(|(_, cand)| cand.id.clone())
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn unavailable_reason(
    cands: &[Candidate<'_>],
    access: &[Access],
    allow: &[AllowSpec],
    active_records: &[RunRecord],
    exclude_run_id: Option<&str>,
    already_tried: &[AccountId],
    continuable_home: Option<usize>,
    model: Option<&str>,
    now: i64,
) -> Unavailable {
    let allowed: Vec<usize> = (0..cands.len())
        .filter(|&i| is_allowed(cands[i].id, allow))
        .collect();
    if allowed.is_empty() {
        return Unavailable {
            reason: "no-eligible-account",
            free_at: None,
        };
    }
    let open: Vec<usize> = allowed
        .into_iter()
        .filter(|&i| rank::takes_new_sessions(&cands[i], now) || continuable_home == Some(i))
        .collect();
    if open.is_empty() {
        return Unavailable {
            reason: "all-disabled",
            free_at: None,
        };
    }
    let signed_in: Vec<usize> = open
        .into_iter()
        .filter(|&i| cands[i].usage.signed_out_at.is_none())
        .collect();
    if signed_in.is_empty() {
        return Unavailable {
            reason: "all-signed-out",
            free_at: None,
        };
    }
    let capable: Vec<usize> = signed_in
        .into_iter()
        .filter(|&i| access[i] != Access::Lacks)
        .collect();
    if capable.is_empty() {
        return Unavailable {
            reason: "no-account-has-model",
            free_at: None,
        };
    }
    let has_room = |i: usize| {
        if continuable_home == Some(i) {
            rank::can_continue(cands[i].usage, model, now)
        } else {
            rank::headroom(cands[i].usage, model, now).is_some_and(|r| r > 0.0)
        }
    };
    if !capable.iter().any(|&i| has_room(i)) {
        let free_at = capable
            .iter()
            .filter_map(|&i| rank::free_at(cands[i].usage, model, now))
            .min();
        return Unavailable {
            reason: "all-full",
            free_at,
        };
    }
    let untried: Vec<usize> = capable
        .into_iter()
        .filter(|&i| !already_tried.contains(cands[i].id))
        .collect();
    if untried.is_empty() {
        return Unavailable {
            reason: "no-eligible-account",
            free_at: None,
        };
    }
    let untried_with_room: Vec<usize> = untried.iter().copied().filter(|&i| has_room(i)).collect();
    if untried_with_room.is_empty() {
        let free_at = untried
            .iter()
            .filter_map(|&i| rank::free_at(cands[i].usage, model, now))
            .min();
        return Unavailable {
            reason: "all-full",
            free_at,
        };
    }
    let busy_accounts: Vec<AccountId> = untried_with_room
        .iter()
        .map(|&i| cands[i].id.clone())
        .collect();
    let free_at = soonest_active_expiry(active_records, &busy_accounts, exclude_run_id);
    Unavailable {
        reason: "all-busy",
        free_at,
    }
}

fn effective_model_for(
    adapter: &Adapter,
    explicit: Option<&str>,
    binding: Option<&Binding>,
) -> Option<String> {
    explicit.map(str::to_owned).or_else(|| {
        adapter
            .last_turn
            .as_ref()
            .and_then(|_| binding?.last_run.model.clone())
    })
}

#[allow(clippy::too_many_arguments)]
fn choose_for_start(
    setup: &CliSetup,
    cands: &[Candidate<'_>],
    access: &[Access],
    allow: &[AllowSpec],
    active_records: &[RunRecord],
    active_counts: &BTreeMap<AccountId, u32>,
    binding: Option<&Binding>,
    model: Option<&str>,
    preference: Option<&crate::store::Preference>,
    primes: Option<&sessions::Primes>,
    now: i64,
) -> Result<PickedAccount, Unavailable> {
    let exclude = build_exclude(cands, access, allow, active_counts, &[]);
    let best_eligible = || {
        rank::order_with_access(cands, access, &setup.rules, model, now, &exclude)
            .first()
            .copied()
    };
    let lacks_model = |index: usize| match access[index] {
        Access::Lacks => true,
        Access::Refused => best_eligible().is_some_and(|best| access[best] < access[index]),
        _ => false,
    };
    let continuable_home = binding.and_then(|binding| {
        let index = setup
            .accounts
            .iter()
            .position(|a| a.id == binding.account)?;
        let usable = is_allowed(&binding.account, allow)
            && !cands[index].usage.disabled()
            && !rank::ended(setup.accounts[index].ends_at, now);
        usable.then_some(index)
    });
    let leave_reason = match binding {
        None => "new",
        Some(binding) => match setup.accounts.iter().position(|a| a.id == binding.account) {
            None => "account-gone",
            Some(_) if !is_allowed(&binding.account, allow) => "account-not-allowed",
            Some(index) if cands[index].usage.disabled() => "account-disabled",
            Some(index) if rank::ended(setup.accounts[index].ends_at, now) => "account-ended",
            Some(index) if cands[index].usage.signed_out_at.is_some() => "account-signed-out",
            Some(index) if lacks_model(index) => "account-lacks-model",
            Some(index) if !rank::can_continue(cands[index].usage, model, now) => "account-spent",
            Some(_) if is_busy(&binding.account, allow, active_counts) => "account-busy",
            Some(index) => {
                return Ok(PickedAccount {
                    index,
                    reason: "stay",
                    primes: false,
                });
            }
        },
    };

    let is_new = leave_reason == "new";
    let selection = rank::select_eligible(
        cands,
        access,
        &setup.rules,
        model,
        now,
        &exclude,
        is_new.then_some(preference).flatten(),
        is_new.then_some(primes).flatten(),
    );
    match selection.next {
        Some((index, selected_by)) => {
            let reason = match selected_by {
                NextReason::Prime => "prime",
                NextReason::Preference => "preference",
                NextReason::Rank | NextReason::Fallback => leave_reason,
            };
            Ok(PickedAccount {
                index,
                reason,
                primes: selected_by == NextReason::Prime,
            })
        }
        None => Err(unavailable_reason(
            cands,
            access,
            allow,
            active_records,
            None,
            &[],
            continuable_home,
            model,
            now,
        )),
    }
}

fn resolve_current(
    adapter: &Adapter,
    paths: &Paths,
    previous: &CliSetup,
    store: &Store,
) -> Result<CliSetup, String> {
    let config = config::load(&paths.config_file).map_err(|error| error.to_string())?;
    let root = paths.accounts_root(adapter.name);
    let mut now = config::resolve(adapter, config.get(adapter.name), &root)
        .map_err(|error| error.to_string())?;
    now.binary.clone_from(&previous.binary);
    let known = |account: &Account| previous.accounts.iter().any(|it| it.id == account.id);
    now.accounts
        .retain(|account| known(account) || !store.load(&account.id).never_signed_in());
    Ok(now)
}

fn refresh_and_resolve(
    adapter: &Adapter,
    paths: &Paths,
    setup: &CliSetup,
    store: &Store,
    sessions: &Sessions,
    session: Option<&str>,
) -> Result<CliSetup, i32> {
    let home = session.map(|sid| sessions.home(sid));
    refresh::stale_with_models(adapter, setup, store, home.as_ref());
    refresh::stale_with_models(adapter, setup, store, None);
    resolve_current(adapter, paths, setup, store).map_err(|error| fail(error, 1))
}

fn account_home(setup: &CliSetup, id: &AccountId) -> Result<PathBuf, i32> {
    setup
        .accounts
        .iter()
        .find(|account| &account.id == id)
        .map(|account| account.home.clone())
        .ok_or_else(|| {
            fail(
                format!("account {id} is no longer in the configured pool"),
                1,
            )
        })
}

fn format_unavailable_text(unavailable: &Unavailable) -> String {
    match unavailable.free_at {
        Some(at) => format!(
            "unavailable: {} (free_at {})",
            unavailable.reason,
            clock::rfc3339(at)
        ),
        None => format!("unavailable: {}", unavailable.reason),
    }
}

/// Read-only dry-run of `run start`.
#[allow(clippy::too_many_arguments)]
pub fn check(
    adapter: &Adapter,
    paths: &Paths,
    setup: &CliSetup,
    store: &Store,
    sessions: &Sessions,
    model: Option<&str>,
    session: Option<&str>,
    allow: &[AllowSpec],
    json: bool,
) -> i32 {
    let setup = match refresh_and_resolve(adapter, paths, setup, store, sessions, session) {
        Ok(setup) => setup,
        Err(code) => return code,
    };
    let now = clock::now();
    let active_records = active_run_records(sessions, now);
    let active_counts = active_run_counts(&active_records, None);
    let recent_starts = sessions.recent_starts(now);
    let pending_until = sessions.pending_until(now);
    let binding = session.and_then(|sid| sessions.get(sid));
    let effective_model = effective_model_for(adapter, model, binding.as_ref());
    let usages = launch::usages(&setup, store, &pending_until, effective_model.as_deref());
    let cands = launch::candidates(&setup, &usages, &recent_starts);
    let access = rank::remote_access(&cands, effective_model.as_deref(), now);
    let preference = store.preference();
    let primes = sessions.primes(now);
    match choose_for_start(
        &setup,
        &cands,
        &access,
        allow,
        &active_records,
        &active_counts,
        binding.as_ref(),
        effective_model.as_deref(),
        preference.as_ref(),
        Some(&primes),
        now,
    ) {
        Ok(picked) => {
            let account = &setup.accounts[picked.index];
            if json {
                print_json(&CheckAvailableJson {
                    available: true,
                    cli: adapter.name,
                    account: account.id.as_str(),
                    home: account.home.display().to_string(),
                    reason: picked.reason,
                });
            } else {
                println!(
                    "{} {} ({})",
                    account.id,
                    account.home.display(),
                    picked.reason
                );
            }
            0
        }
        Err(unavailable) => {
            if json {
                print_json(&CheckUnavailableJson {
                    available: false,
                    cli: adapter.name,
                    account: None,
                    home: None,
                    reason: unavailable.reason,
                    free_at: unavailable.free_at.map(clock::rfc3339),
                });
            } else {
                println!("{}", format_unavailable_text(&unavailable));
            }
            EXIT_UNAVAILABLE
        }
    }
}

fn check_existing_start(
    adapter: &Adapter,
    setup: &CliSetup,
    existing: &RunRecord,
    model: Option<&str>,
    session: Option<&str>,
    now: i64,
    json: bool,
) -> i32 {
    if !existing.is_active(now) {
        let state = if existing.ended_at.is_some() {
            "already ended"
        } else {
            "already expired"
        };
        return fail(format!("run `{}` {state}", existing.run_id), 1);
    }
    if existing.model.as_deref() != model || existing.session.as_deref() != session {
        return fail(
            format!(
                "run `{}` is already active with different --model or --session",
                existing.run_id
            ),
            2,
        );
    }
    let home = match account_home(setup, &existing.account) {
        Ok(home) => home,
        Err(code) => return code,
    };
    if json {
        print_json(&StartAvailableJson {
            available: true,
            cli: adapter.name,
            run_id: &existing.run_id,
            account: existing.account.as_str(),
            home: home.display().to_string(),
            reason: &existing.reason,
            moves: existing.moves,
            expires_at: clock::rfc3339(existing.expires_at),
            reused: true,
        });
    } else {
        println!(
            "{} {} (run_id={}, reason={}, expires_at={}, reused=true)",
            existing.account,
            home.display(),
            existing.run_id,
            existing.reason,
            clock::rfc3339(existing.expires_at)
        );
    }
    0
}

/// Allocates an account for `<run-id>` and records an active remote run.
#[allow(clippy::too_many_arguments)]
pub fn start(
    adapter: &Adapter,
    paths: &Paths,
    setup: &CliSetup,
    store: &Store,
    sessions: &Sessions,
    run_id: &RemoteRunId,
    model: Option<String>,
    session: Option<String>,
    allow: &[AllowSpec],
    ttl: i64,
    json: bool,
) -> i32 {
    // Fast-path idempotency check before refreshing stale accounts.
    {
        let _lock = sessions.lock_picks();
        let now = clock::now();
        if let Some(existing) = load_run(sessions, run_id.as_str()) {
            return check_existing_start(
                adapter,
                setup,
                &existing,
                model.as_deref(),
                session.as_deref(),
                now,
                json,
            );
        }
    }

    let setup =
        match refresh_and_resolve(adapter, paths, setup, store, sessions, session.as_deref()) {
            Ok(setup) => setup,
            Err(code) => return code,
        };

    let now = clock::now();
    let picking = sessions.pick(now);

    if let Some(existing) = load_run(sessions, run_id.as_str()) {
        return check_existing_start(
            adapter,
            &setup,
            &existing,
            model.as_deref(),
            session.as_deref(),
            now,
            json,
        );
    }

    sweep_old_runs(sessions, now);

    let active_records = active_run_records(sessions, now);
    let active_counts = active_run_counts(&active_records, None);
    let binding = session.as_deref().and_then(|sid| sessions.get(sid));
    let effective_model = effective_model_for(adapter, model.as_deref(), binding.as_ref());
    let usages = launch::usages(
        &setup,
        store,
        &picking.pending_until,
        effective_model.as_deref(),
    );
    let cands = launch::candidates(&setup, &usages, &picking.recent_starts);
    let access = rank::remote_access(&cands, effective_model.as_deref(), now);
    let preference = store.preference();
    let primes = sessions.primes(now);

    match choose_for_start(
        &setup,
        &cands,
        &access,
        allow,
        &active_records,
        &active_counts,
        binding.as_ref(),
        effective_model.as_deref(),
        preference.as_ref(),
        Some(&primes),
        now,
    ) {
        Ok(picked) => {
            let account = &setup.accounts[picked.index];
            let resolved_model =
                effective_model.filter(|resolved| Some(resolved.as_str()) != model.as_deref());
            let record = RunRecord {
                run_id: run_id.as_str().to_owned(),
                account: account.id.clone(),
                model,
                resolved_model,
                session,
                reason: picked.reason.to_owned(),
                started_at: now,
                expires_at: now.saturating_add(ttl),
                ended_at: None,
                moves: 0,
                tried: Vec::new(),
                served: false,
                failed: false,
                output_recorded: false,
                home_before: binding,
                end_home: None,
                home_counted: false,
            };
            if let Err(error) = save_run(sessions, &record) {
                return fail(format!("cannot save run `{run_id}`: {error}"), 1);
            }
            picking.record_started(store, &account.id, picked.primes, now);
            let sid = record.session.as_deref().unwrap_or("-");
            store.log(
                now,
                &format!(
                    "remote-start run={} account={} reason={} session={sid} expires-at={}",
                    record.run_id, record.account, record.reason, record.expires_at
                ),
            );
            if json {
                print_json(&StartAvailableJson {
                    available: true,
                    cli: adapter.name,
                    run_id: &record.run_id,
                    account: account.id.as_str(),
                    home: account.home.display().to_string(),
                    reason: &record.reason,
                    moves: record.moves,
                    expires_at: clock::rfc3339(record.expires_at),
                    reused: false,
                });
            } else {
                println!(
                    "{} {} (run_id={}, reason={}, expires_at={})",
                    account.id,
                    account.home.display(),
                    record.run_id,
                    record.reason,
                    clock::rfc3339(record.expires_at)
                );
            }
            0
        }
        Err(unavailable) => {
            store.log(
                now,
                &format!(
                    "remote-no-account run={} reason={}",
                    run_id.as_str(),
                    unavailable.reason
                ),
            );
            if json {
                print_json(&RunUnavailableJson {
                    available: false,
                    cli: adapter.name,
                    run_id: run_id.as_str(),
                    account: None,
                    home: None,
                    reason: unavailable.reason,
                    free_at: unavailable.free_at.map(clock::rfc3339),
                });
            } else {
                println!("{}", format_unavailable_text(&unavailable));
            }
            EXIT_UNAVAILABLE
        }
    }
}

fn read_output_lines(output: Option<&str>) -> Result<Vec<Vec<u8>>, i32> {
    let mut lines = Vec::new();
    let mut read_all = |mut reader: Box<dyn BufRead>| -> io::Result<()> {
        loop {
            let mut line = Vec::new();
            let count = reader.read_until(b'\n', &mut line)?;
            if count == 0 {
                break;
            }
            lines.push(line);
        }
        Ok(())
    };
    match output {
        None | Some("-") => {
            let stdin = io::stdin();
            let reader = BufReader::new(stdin.lock());
            read_all(Box::new(reader))
                .map_err(|error| fail(format!("cannot read stdin: {error}"), 1))?;
        }
        Some(path) => {
            let file = fs::File::open(Path::new(path))
                .map_err(|error| fail(format!("cannot open `{path}`: {error}"), 1))?;
            read_all(Box::new(BufReader::new(file)))
                .map_err(|error| fail(format!("cannot read `{path}`: {error}"), 1))?;
        }
    }
    Ok(lines)
}

fn account_for_record(setup: &CliSetup, id: &AccountId) -> Account {
    setup
        .accounts
        .iter()
        .find(|account| &account.id == id)
        .cloned()
        .unwrap_or_else(|| Account {
            id: id.clone(),
            home: PathBuf::new(),
            priority: 0,
            ends_at: None,
            cordon: false,
        })
}

fn is_error_event(event: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(event) else {
        return false;
    };
    value["is_error"] == true
        || matches!(value["type"].as_str(), Some("turn.failed" | "error"))
        || value["status"] == "ERROR"
        || value["result"]["status"] == "ERROR"
}

/// Applies already-read CLI stdout lines to `record.account` while the caller holds `.pick.lock`.
/// Lock order matches `Picking::record_started` (`.pick.lock` -> per-account `Store` lock).
fn apply_output_lines(
    adapter: &Adapter,
    setup: &CliSetup,
    store: &Store,
    sessions: &Sessions,
    record: &mut RunRecord,
    lines: &[Vec<u8>],
    update_home: bool,
) -> (RecordJson, Option<String>) {
    let account = account_for_record(setup, &record.account);
    let effective_model = record.effective_model().map(str::to_owned);
    let quota = store.quota(effective_model.as_deref());

    let mut signals = 0u32;
    let mut served = false;
    let mut limited = false;
    let mut signed_out = false;
    let mut disabled = false;
    let mut model_refused = false;
    let mut failed = false;
    let mut learned_session: Option<String> = None;
    let mut last_run_model: Option<String> = None;

    for line in lines {
        for event in observe::events(line, false) {
            let signal = (adapter.classify)(event);
            if signal != Signal::Pass {
                signals = signals.saturating_add(1);
            }
            if let Signal::SessionId(named) = &signal
                && sessions::is_session_id(named)
                && record.session.is_none()
                && learned_session.is_none()
            {
                learned_session = Some(named.clone());
            }
            let event_served = (adapter.served)(event);
            if event_served {
                served = true;
                observe::serve_model(store, &account.id, effective_model.as_deref());
            } else if is_error_event(event) {
                failed = true;
            }
            match &signal {
                Signal::Rejected(_)
                | Signal::LimitReached { .. }
                | Signal::ModelLimitReached { .. }
                | Signal::BillingSuspended { .. } => {
                    limited = true;
                    failed = true;
                }
                Signal::SignedOut { .. } => {
                    signed_out = true;
                    failed = true;
                }
                Signal::Disabled { .. } => {
                    disabled = true;
                    failed = true;
                }
                Signal::Unauthenticated => {
                    failed = true;
                }
                Signal::Response {
                    refused: true,
                    unauthenticated,
                    ..
                } => {
                    failed = true;
                    if *unauthenticated {
                        observe::doubt(store, &account, clock::now());
                    }
                }
                Signal::ModelRefused { model } => {
                    model_refused = true;
                    failed = true;
                    if adapter.last_turn.is_some() {
                        last_run_model = Some(model.clone());
                    }
                }
                _ => {}
            }
            match signal {
                Signal::ClaudeWeek(week, update) => {
                    let source = WeekSource::Turn(week, update);
                    if let Err(error) = store.record_week(&account.id, record.started_at, source) {
                        eprintln!("harness-switch: cannot record usage: {error}");
                    }
                }
                signal => {
                    observe::record_since(store, &account, signal, quota, Some(record.started_at));
                }
            }
        }
    }

    if record.session.is_none()
        && let Some(sid) = learned_session
    {
        record.home_before = sessions.get(&sid);
        record.session = Some(sid);
    }
    record.output_recorded = true;
    record.served |= served;
    record.failed |= failed;
    if update_home
        && let Some(sid) = record.session.as_deref()
        && (served || last_run_model.is_some())
    {
        let mut home = sessions.home_from_known(sid, record.home_before.clone());
        if let Some(ref refused_model) = last_run_model {
            home.last_run.model = Some(refused_model.clone());
        }
        if record.served {
            home.ran_on_locked(&record.account, true);
        } else {
            home.leave_word_locked();
        }
        record.home_before = home.known;
    }

    (
        RecordJson {
            cli: adapter.name,
            run_id: record.run_id.clone(),
            account: record.account.to_string(),
            session: record.session.clone(),
            signals,
            served,
            limited,
            signed_out,
            disabled,
            model_refused,
        },
        last_run_model,
    )
}

fn ingest_output(
    adapter: &Adapter,
    setup: &CliSetup,
    store: &Store,
    sessions: &Sessions,
    run_id: &RemoteRunId,
    output: Option<&str>,
) -> Result<RecordJson, i32> {
    let mut reading = {
        let _lock = sessions.lock_picks();
        let mut record = load_run(sessions, run_id.as_str())
            .ok_or_else(|| fail(format!("unknown run `{run_id}`"), 1))?;
        if !record.output_recorded {
            record.output_recorded = true;
            save_run(sessions, &record)
                .map_err(|error| fail(format!("cannot save run `{run_id}`: {error}"), 1))?;
        }
        record
    };
    let lines = read_output_lines(output)?;
    let _lock = sessions.lock_picks();
    let mut record = load_run(sessions, run_id.as_str())
        .ok_or_else(|| fail(format!("unknown run `{run_id}`"), 1))?;
    if record.moves != reading.moves
        || record.account != reading.account
        || record.started_at != reading.started_at
    {
        return Ok(apply_output_lines(
            adapter,
            setup,
            store,
            sessions,
            &mut reading,
            &lines,
            false,
        )
        .0);
    }
    let ended = record.ended_at.is_some();
    let (summary, refused_model) =
        apply_output_lines(adapter, setup, store, sessions, &mut record, &lines, !ended);
    if ended && record.session.is_some() {
        record.queue_late_home(summary.served, refused_model);
    }
    save_run(sessions, &record)
        .map_err(|error| fail(format!("cannot save run `{run_id}`: {error}"), 1))?;
    finish_end_home(sessions, &mut record);
    Ok(summary)
}

fn emit_next_reused(adapter: &Adapter, setup: &CliSetup, record: &RunRecord, json: bool) -> i32 {
    let home = match account_home(setup, &record.account) {
        Ok(home) => home,
        Err(code) => return code,
    };
    let previous = record.tried.last().map(AccountId::as_str);
    if json {
        print_json(&NextAvailableJson {
            available: true,
            cli: adapter.name,
            run_id: &record.run_id,
            account: record.account.as_str(),
            previous_account: previous,
            home: home.display().to_string(),
            reason: "switch",
            moves: record.moves,
            expires_at: clock::rfc3339(record.expires_at),
            reused: true,
        });
    } else {
        println!(
            "{} {} (run_id={}, moves={}, expires_at={}, reused=true)",
            record.account,
            home.display(),
            record.run_id,
            record.moves,
            clock::rfc3339(record.expires_at)
        );
    }
    0
}

fn validate_next_state(record: &RunRecord, step: Option<u32>, now: i64) -> Result<bool, i32> {
    if !record.is_active(now) {
        let state = if record.ended_at.is_some() {
            "already ended"
        } else {
            "already expired"
        };
        return Err(fail(format!("run `{}` {state}", record.run_id), 1));
    }
    if let Some(step) = step {
        if step == record.moves {
            return Ok(true);
        }
        if step != record.moves + 1 {
            return Err(fail(
                format!(
                    "invalid --step {step} for run `{}` (current moves: {})",
                    record.run_id, record.moves
                ),
                2,
            ));
        }
    }
    Ok(false)
}

/// Switches an active remote run to the next eligible account on the same machine.
#[allow(clippy::too_many_arguments)]
pub fn next(
    adapter: &Adapter,
    paths: &Paths,
    setup: &CliSetup,
    store: &Store,
    sessions: &Sessions,
    run_id: &RemoteRunId,
    step: Option<u32>,
    output: Option<&str>,
    model: Option<Option<String>>,
    session: Option<String>,
    allow: &[AllowSpec],
    ttl: Option<i64>,
    json: bool,
) -> i32 {
    let initial = {
        let _lock = sessions.lock_picks();
        let now = clock::now();
        let Some(existing) = load_run(sessions, run_id.as_str()) else {
            return fail(format!("unknown run `{run_id}`"), 1);
        };
        match validate_next_state(&existing, step, now) {
            Ok(true) => return emit_next_reused(adapter, setup, &existing, json),
            Ok(false) => existing,
            Err(code) => return code,
        }
    };

    let lines = match output {
        Some(path) => match read_output_lines(Some(path)) {
            Ok(lines) => Some(lines),
            Err(code) => return code,
        },
        None => None,
    };

    let refresh_session = session.as_deref().or(initial.session.as_deref());
    let setup = match refresh_and_resolve(adapter, paths, setup, store, sessions, refresh_session) {
        Ok(setup) => setup,
        Err(code) => return code,
    };

    let now = clock::now();
    let picking = sessions.pick(now);

    let Some(mut record) = load_run(sessions, run_id.as_str()) else {
        return fail(format!("unknown run `{run_id}`"), 1);
    };
    match validate_next_state(&record, step, now) {
        Ok(true) => return emit_next_reused(adapter, &setup, &record, json),
        Ok(false) => {}
        Err(code) => return code,
    }

    if let Some(lines) = &lines {
        apply_output_lines(adapter, &setup, store, sessions, &mut record, lines, true);
        if let Err(error) = save_run(sessions, &record) {
            return fail(format!("cannot save run `{run_id}`: {error}"), 1);
        }
    }

    let effective_session = session.or_else(|| record.session.clone());
    let binding = effective_session
        .as_deref()
        .and_then(|sid| sessions.get(sid));
    let (next_model, effective_model) = match model {
        Some(override_model) => {
            let effective =
                effective_model_for(adapter, override_model.as_deref(), binding.as_ref());
            (override_model, effective)
        }
        None => {
            let effective = record
                .effective_model()
                .map(str::to_owned)
                .or_else(|| effective_model_for(adapter, None, binding.as_ref()));
            (record.model.clone(), effective)
        }
    };

    let active_records = active_run_records(sessions, now);
    let active_counts = active_run_counts(&active_records, Some(run_id.as_str()));
    let usages = launch::usages(
        &setup,
        store,
        &picking.pending_until,
        effective_model.as_deref(),
    );
    let cands = launch::candidates(&setup, &usages, &picking.recent_starts);
    let access = rank::remote_access(&cands, effective_model.as_deref(), now);

    let mut already_tried = record.tried.clone();
    already_tried.push(record.account.clone());
    let exclude = build_exclude(&cands, &access, allow, &active_counts, &already_tried);

    let selection = rank::select_eligible(
        &cands,
        &access,
        &setup.rules,
        effective_model.as_deref(),
        now,
        &exclude,
        None,
        None,
    );

    match selection.next {
        Some((index, _)) => {
            let old_account = record.account.clone();
            let new_account = &setup.accounts[index];
            record.tried.push(old_account.clone());
            record.account = new_account.id.clone();
            record.moves = record.moves.saturating_add(1);
            record.reason = "switch".to_owned();
            record.served = false;
            record.failed = false;
            record.output_recorded = false;
            record.resolved_model =
                effective_model.filter(|resolved| Some(resolved.as_str()) != next_model.as_deref());
            record.model = next_model;
            record.session = effective_session;
            if let Some(ttl) = ttl {
                record.expires_at = now.saturating_add(ttl);
            }
            record.home_before = binding;
            if let Err(error) = save_run(sessions, &record) {
                return fail(format!("cannot save run `{run_id}`: {error}"), 1);
            }
            picking.record_started(store, &new_account.id, false, now);
            store.log(
                now,
                &format!(
                    "remote-switch run={} from={} to={} moves={}",
                    record.run_id, old_account, record.account, record.moves
                ),
            );
            if json {
                print_json(&NextAvailableJson {
                    available: true,
                    cli: adapter.name,
                    run_id: &record.run_id,
                    account: new_account.id.as_str(),
                    previous_account: Some(old_account.as_str()),
                    home: new_account.home.display().to_string(),
                    reason: "switch",
                    moves: record.moves,
                    expires_at: clock::rfc3339(record.expires_at),
                    reused: false,
                });
            } else {
                println!(
                    "{} {} (run_id={}, moves={}, expires_at={})",
                    new_account.id,
                    new_account.home.display(),
                    record.run_id,
                    record.moves,
                    clock::rfc3339(record.expires_at)
                );
            }
            0
        }
        None => {
            let unavailable = unavailable_reason(
                &cands,
                &access,
                allow,
                &active_records,
                Some(run_id.as_str()),
                &already_tried,
                None,
                effective_model.as_deref(),
                now,
            );
            store.log(
                now,
                &format!(
                    "remote-no-account run={} reason={}",
                    record.run_id, unavailable.reason
                ),
            );
            if json {
                print_json(&RunUnavailableJson {
                    available: false,
                    cli: adapter.name,
                    run_id: &record.run_id,
                    account: None,
                    home: None,
                    reason: unavailable.reason,
                    free_at: unavailable.free_at.map(clock::rfc3339),
                });
            } else {
                println!("{}", format_unavailable_text(&unavailable));
            }
            EXIT_UNAVAILABLE
        }
    }
}

/// Feeds official CLI output into harness-switch's existing readers for `<run-id>`.
pub fn record(
    adapter: &Adapter,
    setup: &CliSetup,
    store: &Store,
    sessions: &Sessions,
    run_id: &RemoteRunId,
    output: Option<&str>,
    json: bool,
) -> i32 {
    match ingest_output(adapter, setup, store, sessions, run_id, output) {
        Ok(summary) => {
            if json {
                print_json(&summary);
            } else {
                println!(
                    "recorded run={} account={} signals={} served={}",
                    summary.run_id, summary.account, summary.signals, summary.served
                );
            }
            0
        }
        Err(code) => code,
    }
}

fn finish_end_home(sessions: &Sessions, record: &mut RunRecord) {
    let (Some(sid), Some(end)) = (record.session.as_deref(), &record.end_home) else {
        return;
    };
    // A previous attempt may already have written the home. A later binding always wins.
    let Ok(mut current) = sessions.try_get(sid) else {
        return;
    };
    let mut bind = end.should_bind();
    let mut write = current == end.before;
    if let Some(binding) = current
        .as_ref()
        .filter(|binding| binding.written_by(end.run))
    {
        // More output may have arrived before we could acknowledge our write. A
        // refusal note alone leaves the run count unchanged, so an answer can still bind.
        bind &= end
            .before
            .as_ref()
            .is_some_and(|old| old.runs == binding.runs);
        write =
            bind || (end.refused_model.is_some() && binding.last_run.model != end.refused_model);
        record.home_before = current.clone();
    }
    if write {
        let mut home = sessions.home_from_known(sid, record.home_before.clone());
        if end.run != RunId::default() {
            home.run = end.run;
        }
        home.last_run.model = end.refused_model.clone();
        if bind {
            home.ran_on_locked(&record.account, true);
        } else {
            home.leave_word_locked();
        }
        let Ok(after) = sessions.try_get(sid) else {
            return;
        };
        if after == current {
            return;
        }
        current = after;
    }
    if current
        .as_ref()
        .is_some_and(|binding| binding.written_by(end.run))
    {
        record.home_before = current;
        record.home_counted |= end.should_bind();
    }
    record.end_home = None;
    // The saved intent is safe to replay if this final save fails.
    if let Err(error) = save_run(sessions, record) {
        eprintln!(
            "harness-switch: cannot clear session update for run `{}`: {error}",
            record.run_id
        );
    }
}

/// Ends a remote run (idempotent). Never reads stdin unless `--output -` is explicitly passed.
pub fn end(
    adapter: &Adapter,
    setup: &CliSetup,
    store: &Store,
    sessions: &Sessions,
    run_id: &RemoteRunId,
    output: Option<&str>,
    json: bool,
) -> i32 {
    {
        let _lock = sessions.lock_picks();
        if load_run(sessions, run_id.as_str()).is_none() {
            return fail(format!("unknown run `{run_id}`"), 1);
        }
    }

    let lines = match output {
        Some(path) => match read_output_lines(Some(path)) {
            Ok(lines) => Some(lines),
            Err(code) => return code,
        },
        None => None,
    };

    let _lock = sessions.lock_picks();
    let now = clock::now();
    let Some(mut record) = load_run(sessions, run_id.as_str()) else {
        return fail(format!("unknown run `{run_id}`"), 1);
    };
    if let Some(ended_at) = record.ended_at {
        finish_end_home(sessions, &mut record);
        if json {
            print_json(&EndJson {
                cli: adapter.name,
                run_id: &record.run_id,
                account: record.account.as_str(),
                session: record.session.as_deref(),
                ended_at: clock::rfc3339(ended_at),
                already_ended: true,
            });
        } else {
            println!(
                "ended run={} account={} (already ended)",
                record.run_id, record.account
            );
        }
        return 0;
    }

    let refused_model = lines.as_ref().and_then(|lines| {
        apply_output_lines(adapter, setup, store, sessions, &mut record, lines, false).1
    });
    let bind = record.served || (!record.failed && !record.output_recorded);
    if let Some(sid) = record.session.as_deref()
        && (bind || refused_model.is_some())
    {
        record.end_home = Some(EndHome {
            before: sessions.get(sid),
            refused_model: if bind { None } else { refused_model },
            bind: Some(bind),
            run: RunId::new(),
        });
    }
    record.ended_at = Some(now);
    if let Err(error) = save_run(sessions, &record) {
        return fail(format!("cannot save run `{run_id}`: {error}"), 1);
    }
    finish_end_home(sessions, &mut record);
    store.log(
        now,
        &format!(
            "remote-end run={} account={} served={} failed={}",
            record.run_id, record.account, record.served, record.failed
        ),
    );
    if json {
        print_json(&EndJson {
            cli: adapter.name,
            run_id: &record.run_id,
            account: record.account.as_str(),
            session: record.session.as_deref(),
            ended_at: clock::rfc3339(now),
            already_ended: false,
        });
    } else {
        println!("ended run={} account={}", record.run_id, record.account);
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rank::Rules;
    use crate::scratch::Scratch;
    use crate::usage::{Usage, Window};

    const NOW: i64 = 1_796_700_000;

    fn account(name: &str, priority: i64) -> Account {
        Account {
            id: AccountId::new(name),
            home: PathBuf::from(format!("/homes/{name}")),
            priority,
            ends_at: None,
            cordon: false,
        }
    }

    fn setup_of(accounts: Vec<Account>) -> CliSetup {
        CliSetup {
            binary: PathBuf::from("claude"),
            accounts,
            rules: Rules::default(),
            sticky_seconds: 3_600,
        }
    }

    fn run_record(id: &str, acct: &str, started_at: i64, expires_at: i64) -> RunRecord {
        RunRecord {
            run_id: id.to_owned(),
            account: AccountId::new(acct),
            model: None,
            resolved_model: None,
            session: None,
            reason: "new".to_owned(),
            started_at,
            expires_at,
            ended_at: None,
            moves: 0,
            tried: Vec::new(),
            served: false,
            failed: false,
            output_recorded: false,
            home_before: None,
            end_home: None,
            home_counted: false,
        }
    }

    #[cfg(unix)]
    #[test]
    fn late_refusal_after_recovered_end_survives_read_only_sessions() {
        check_late_refusal(false);
    }

    #[cfg(unix)]
    #[test]
    fn late_refusal_survives_an_unreadable_binding() {
        check_late_refusal(true);
    }

    #[cfg(unix)]
    fn check_late_refusal(unreadable: bool) {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let dir = Scratch::new("late-refusal");
        let sessions = Sessions::new(&dir, "codex");
        let store = Store::new(&dir, "codex");
        let setup = setup_of(vec![]);
        let adapter = &crate::codex::ADAPTER;
        let id = RemoteRunId::parse("job").expect("run id");
        let sid = "11111111-1111-1111-1111-111111111111";
        let mut job = run_record("job", "a", NOW, NOW + 60);
        job.session = Some(sid.to_owned());
        save_run(&sessions, &job).expect("fake run");
        let runs = sessions.runs_dir();
        let homes = runs.parent().expect("sessions");
        let finish = || end(adapter, &setup, &store, &sessions, &id, None, true);
        let output = dir.join("output.json");
        let refusal = r#"{"type":"turn.failed","error":{"message":"The 'gpt-6.3-astra' model is not supported when using Codex with a ChatGPT account."}}"#;
        fs::write(&output, refusal).expect("refusal");
        let ingest = || ingest_output(adapter, &setup, &store, &sessions, &id, output.to_str());

        let permissions = fs::metadata(homes).expect("sessions").permissions();
        fs::set_permissions(homes, fs::Permissions::from_mode(0o500)).expect("block end");
        let ended = finish();
        fs::set_permissions(homes, permissions).expect("restore");
        assert_eq!(ended, 0);
        assert!(sessions.get(sid).is_none());
        assert_eq!(finish(), 0);
        let bound = sessions.get(sid).expect("recovered binding");
        assert_eq!(bound.runs, 1);

        let binding = homes.join(format!("{sid}.json"));
        let (blocked, mode) = if unreadable {
            (binding.as_path(), 0)
        } else {
            (homes, 0o500)
        };
        let original = fs::metadata(blocked).expect("storage").permissions();
        fs::set_permissions(blocked, fs::Permissions::from_mode(mode)).expect("block note");
        let recorded = ingest();
        fs::set_permissions(blocked, original).expect("restore");
        assert!(recorded.expect("record").model_refused);
        assert_eq!(sessions.get(sid).as_ref(), Some(&bound));
        let pending = load_run(&sessions, "job")
            .expect("run")
            .end_home
            .expect("pending note");
        assert_eq!(pending.refused_model.as_deref(), Some("gpt-6.3-astra"));

        assert_eq!(finish(), 0);
        let saved = sessions.get(sid).expect("recovered note");
        assert_eq!(saved.last_run.model, pending.refused_model);
        assert_eq!(saved.last_run_by, pending.run);
        assert_eq!(saved.runs, bound.runs);
        let inode = || fs::metadata(&binding).expect("binding").ino();
        let recovered = inode();
        assert_eq!(finish(), 0);
        assert_eq!(inode(), recovered);
        assert_eq!(sessions.get(sid).as_ref(), Some(&saved));

        // The output marker already exists, so this blocks the final run save.
        let ended_job = load_run(&sessions, "job").expect("ended job");
        fs::write(&output, refusal.replace("gpt-6.3-astra", "gpt-5")).expect("another refusal");
        let writable = fs::metadata(&runs).expect("runs").permissions();
        fs::set_permissions(&runs, fs::Permissions::from_mode(0o500)).expect("block run");
        let failed = ingest();
        fs::set_permissions(&runs, writable).expect("restore runs");
        assert_eq!(failed.err(), Some(1));
        assert_eq!(sessions.get(sid), Some(saved));
        assert_eq!(load_run(&sessions, "job"), Some(ended_job));
    }

    #[test]
    fn run_id_validation_accepts_safe_ids_and_rejects_bad_ones() {
        for good in ["job-1", "a", "GH_run.123-456", &"x".repeat(128)] {
            assert!(RemoteRunId::parse(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            ".hidden",
            "..",
            "../escape",
            "a/b",
            "a\\b",
            "has space",
            "semi;colon",
            &"x".repeat(129),
        ] {
            assert!(RemoteRunId::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn allow_spec_parses_uncapped_and_capped_entries() {
        assert_eq!(
            AllowSpec::parse("acctA"),
            Ok(AllowSpec {
                account: AccountId::new("acctA"),
                max_active: None,
            })
        );
        assert_eq!(
            AllowSpec::parse("acctB=3"),
            Ok(AllowSpec {
                account: AccountId::new("acctB"),
                max_active: Some(3),
            })
        );
        assert_eq!(
            AllowSpec::parse("acctC=0"),
            Ok(AllowSpec {
                account: AccountId::new("acctC"),
                max_active: Some(0),
            })
        );
        for bad in ["", "=1", "acct=", "acct=-1", "acct=abc"] {
            assert!(AllowSpec::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn run_record_activity_and_retention_boundaries() {
        let mut active = run_record("r1", "a", NOW - 10, NOW + 10);
        assert!(active.is_active(NOW));
        assert!(!active.is_expired_retention(NOW));
        assert!(!active.is_active(NOW + 10));
        assert!(!active.is_expired_retention(NOW + 10 + RETENTION_SECONDS - 1));
        assert!(active.is_expired_retention(NOW + 10 + RETENTION_SECONDS));

        active.ended_at = Some(NOW);
        assert!(!active.is_active(NOW));
        assert!(!active.is_expired_retention(NOW + RETENTION_SECONDS - 1));
        assert!(active.is_expired_retention(NOW + RETENTION_SECONDS));
    }

    #[test]
    fn sweep_keeps_recent_ended_runs_and_deletes_old_ones() {
        let dir = Scratch::new("remote-sweep");
        let sessions = Sessions::new(&dir, "claude");
        let active = run_record("active", "a", NOW - 10, NOW + 60);
        let mut recent_end = run_record("recent", "a", NOW - 100, NOW + 60);
        recent_end.ended_at = Some(NOW - RETENTION_SECONDS + 10);
        let mut old_end = run_record("old-end", "a", NOW - 200_000, NOW - 190_000);
        old_end.ended_at = Some(NOW - RETENTION_SECONDS);
        let old_expired = run_record("old-exp", "a", NOW - 200_000, NOW - RETENTION_SECONDS);
        for record in [&active, &recent_end, &old_end, &old_expired] {
            save_run(&sessions, record).expect("save");
        }
        sweep_old_runs(&sessions, NOW);
        assert!(load_run(&sessions, "active").is_some());
        assert!(load_run(&sessions, "recent").is_some());
        assert!(load_run(&sessions, "old-end").is_none());
        assert!(load_run(&sessions, "old-exp").is_none());
    }

    #[test]
    fn unavailable_reason_precedence_and_free_at() {
        let setup = setup_of(vec![account("a", 0), account("b", 1)]);
        let mut u_a = Usage::default();
        let mut u_b = Usage::default();

        // 1. No allowed account
        let usages = vec![
            (AccountId::new("a"), u_a.clone()),
            (AccountId::new("b"), u_b.clone()),
        ];
        let cands = launch::candidates(&setup, &usages, &BTreeMap::new());
        let acc = rank::remote_access(&cands, None, NOW);
        let only_zero = [AllowSpec::parse("a=0").expect("allow")];
        let res = unavailable_reason(&cands, &acc, &only_zero, &[], None, &[], None, None, NOW);
        assert_eq!(res.reason, "no-eligible-account");

        // 2. All disabled
        u_a.disabled_by_user = true;
        u_b.disabled_at = Some(NOW - 5);
        let usages = vec![
            (AccountId::new("a"), u_a.clone()),
            (AccountId::new("b"), u_b.clone()),
        ];
        let cands = launch::candidates(&setup, &usages, &BTreeMap::new());
        let acc = rank::remote_access(&cands, None, NOW);
        let res = unavailable_reason(&cands, &acc, &[], &[], None, &[], None, None, NOW);
        assert_eq!(res.reason, "all-disabled");

        // 3. All signed out
        u_a = Usage {
            signed_out_at: Some(NOW - 5),
            ..Usage::default()
        };
        u_b = Usage {
            signed_out_at: Some(NOW - 5),
            ..Usage::default()
        };
        let usages = vec![
            (AccountId::new("a"), u_a.clone()),
            (AccountId::new("b"), u_b.clone()),
        ];
        let cands = launch::candidates(&setup, &usages, &BTreeMap::new());
        let acc = rank::remote_access(&cands, None, NOW);
        let res = unavailable_reason(&cands, &acc, &[], &[], None, &[], None, None, NOW);
        assert_eq!(res.reason, "all-signed-out");

        // 4. All full across already-tried accounts returns soonest free_at
        u_a = Usage {
            windows: [("five_hour".to_owned(), Window::new(1.0, NOW + 1_800))].into(),
            ..Usage::default()
        };
        u_b = Usage {
            windows: [("five_hour".to_owned(), Window::new(1.0, NOW + 7_200))].into(),
            ..Usage::default()
        };
        let usages = vec![(AccountId::new("a"), u_a), (AccountId::new("b"), u_b)];
        let cands = launch::candidates(&setup, &usages, &BTreeMap::new());
        let acc = rank::remote_access(&cands, None, NOW);
        let tried = [AccountId::new("a"), AccountId::new("b")];
        let res = unavailable_reason(&cands, &acc, &[], &[], None, &tried, None, None, NOW);
        assert_eq!(res.reason, "all-full");
        assert_eq!(res.free_at, Some(NOW + 1_800));

        // 5. All busy returns soonest active expiry
        let usages = vec![
            (AccountId::new("a"), Usage::default()),
            (AccountId::new("b"), Usage::default()),
        ];
        let cands = launch::candidates(&setup, &usages, &BTreeMap::new());
        let acc = rank::remote_access(&cands, None, NOW);
        let allow = [
            AllowSpec::parse("a=1").expect("allow"),
            AllowSpec::parse("b=1").expect("allow"),
        ];
        let runs = [
            run_record("r1", "a", NOW - 10, NOW + 900),
            run_record("r2", "b", NOW - 10, NOW + 300),
        ];
        let res = unavailable_reason(&cands, &acc, &allow, &runs, None, &[], None, None, NOW);
        assert_eq!(res.reason, "all-busy");
        assert_eq!(res.free_at, Some(NOW + 300));
    }
}
