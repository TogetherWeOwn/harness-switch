//! Which account each session last ran on, so its next launch goes back there: the account has the session's prompt cache,
//! and it is the only one where some models can read the reasoning of its earlier turns.
//!
//! One small JSON file per session in `<state>/<cli>-sessions/<session-id>.json`:
//! `{"account":"a","bound_at":1796700000,"seen_at":1796700300,"moves":0}`. Only session ids that are UUIDs are stored, so
//! a file name never holds anything else. Files are replaced by rename, like the usage files. A launch reads only the file of
//! its own session, so it takes no longer with thousands of them. A run on another account than the one on file changes
//! that only once the account has served the session ([`Home`]). `"last_run"` holds what the next start has to know of a run
//! whose output nobody read, or whose model an account refused ([`LastRun`]). `"last_run_by"` says which run
//! that is from ([`RunId`]), and `"runs"` counts those that had the session.
//!
//! A launch or switch drops a start marker in `<state>/<cli>-sessions/starts/`, holding just the account id, once its CLI
//! gets a prompt. A priming pick then claims its minute in `<state>/<cli>-sessions/primes/<minute>.prime`, holding the
//! account id too.
//!
//! Until that prompt the start is pending: a marker in `<state>/<cli>-sessions/pending/` holds the account id and, for a
//! priming pick, a second line `prime`. So storm control sees a burst of starts before any of them has a prompt. The
//! wrapper keeps the marker share-locked and removes it when the CLI ends. The lock tells the marker of a killed wrapper.
//!
//! Every pick holds `<state>/<cli>-sessions/.pick.lock` from reading the starts to writing its own, so wrappers that
//! start at once each see the others' picks. A [`Home`] holds it from reading a session's file to writing it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::clock;
use crate::store::Store;
use crate::usage::AccountId;

pub const STORM_WINDOW: i64 = 60;

pub const PRIME_SPACING: i64 = 60;

pub const PRIME_COOLDOWN: i64 = 3600;

/// How long a session's account is remembered after its last activity. By default Claude Code deletes a conversation after
/// 30 days too, and then nothing is left to resume.
const REMEMBERED: i64 = 30 * 86_400;

/// How often a launch looks through all bindings for old ones.
const SWEEP_SPACING: i64 = 86_400;

/// How long a start without a prompt counts. Of 3,501 Claude Code starts that got one, 3,496 had it within this time.
pub const PENDING_WINDOW: i64 = 15;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Binding {
    pub account: AccountId,
    /// When the session started on this account.
    pub bound_at: i64,
    /// The session's latest activity there, such as a usage reading or the end of a turn.
    pub seen_at: i64,
    /// How often the session changed its account. A session can leave and come back within one second, and then `bound_at`
    /// is the same. Files of older versions have no count.
    #[serde(default)]
    pub moves: u64,
    #[serde(default, skip_serializing_if = "LastRun::is_plain")]
    pub last_run: LastRun,
    /// The run that `last_run` is from.
    #[serde(default)]
    pub last_run_by: RunId,
    /// How many runs have had the session here, without those that could not start. The last one of them that cannot start
    /// takes the record along. Files of older versions have no count, but a run made each.
    #[serde(default = "one")]
    pub runs: u32,
}

const fn one() -> u32 {
    1
}

/// One run of harness-switch with a session. Of two, the one that began later is greater, and the one that files of older
/// versions leave out is the least.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RunId {
    /// In microseconds. No two runs of one process have the same.
    began: i64,
    process: u32,
}

/// What the next start of a session has to know of its last run. Most runs leave nothing here.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LastRun {
    /// The model that an account refused it, or may have.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unread: Option<Unread>,
}

/// A run whose output nobody read, so its account may have refused the model without a word to us.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unread {
    pub account: AccountId,
    /// In milliseconds. The turn before it can be from the same second.
    pub since: i64,
}

impl RunId {
    pub(crate) fn new() -> Self {
        static LAST: AtomicI64 = AtomicI64::new(0);
        let now = clock::now_us();
        let after = |last: i64| now.max(last + 1);
        let next = |last| Some(after(last));
        let last = LAST.fetch_update(Ordering::SeqCst, Ordering::SeqCst, next);
        Self {
            began: last.map_or(now, after),
            process: std::process::id(),
        }
    }
}

impl LastRun {
    fn is_plain(&self) -> bool {
        self == &Self::default()
    }
}

impl Binding {
    /// Older files without a run id cannot identify a previous write.
    pub(crate) fn written_by(&self, run: RunId) -> bool {
        run != RunId::default() && self.last_run_by == run
    }

    /// Whether the session has stayed on its account from `earlier` to this binding.
    fn continues(&self, earlier: &Self) -> bool {
        self.account == earlier.account
            && self.bound_at == earlier.bound_at
            && self.moves == earlier.moves
    }
}

#[derive(Clone)]
pub struct Sessions {
    dir: PathBuf,
}

/// One account pick, holding the CLI's pick lock from before the starts were read until it drops. Only a pick can
/// record a start, so no pick leaves the lock out.
pub struct Picking<'a> {
    /// Per account: sessions started in the last [`STORM_WINDOW`].
    pub recent_starts: BTreeMap<AccountId, u32>,
    /// Per account: until when a start there without a prompt counts.
    pub pending_until: BTreeMap<AccountId, i64>,
    sessions: &'a Sessions,
    /// `None` when the lock could not be taken: the pick still happens.
    _lock: Option<fs::File>,
}

/// The start of one CLI process. It is pending until [`Start::prompted`]. Dropped before that, it never was.
pub struct Start {
    sessions: Sessions,
    store: Store,
    /// What the names of its markers have in common.
    id: String,
    account: AccountId,
    at: i64,
    primes: bool,
    prompted: bool,
    /// The pending marker, locked. `None` when it could not be written, and once the start counts for good.
    marker: Option<(PathBuf, fs::File)>,
}

struct Pending {
    id: String,
    account: AccountId,
    at: i64,
    primes: bool,
}

/// What one run may record of where its session lives. The account the session last ran on is its home, and a start on
/// another one can fail: that must not take the session away from an account that can serve it later.
#[derive(Clone)]
pub struct Home {
    sessions: Sessions,
    session: String,
    pub(crate) run: RunId,
    /// What the file said when the run began, or what the run has written since.
    pub known: Option<Binding>,
    /// What this run leaves for the next start. [`Home::ran_on`] writes it, unless a run that began later has left something.
    pub last_run: LastRun,
    /// What the file said there before this run. `Some` once the file counts the run.
    replaced: Option<(RunId, LastRun)>,
    /// An account has served the session in this run.
    served: bool,
    /// A prompt failed, and no account has served the session in this run. Until one does, the run records nothing.
    failed: bool,
}

/// Claude and Codex session ids are UUIDs. Anything else is never used as a file name.
pub fn is_session_id(value: &str) -> bool {
    value.len() == 36
        && value.char_indices().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// A session as messages and the log name it. An ACP host can use any text as an id, so only a real one is shown.
pub fn shown(session: &str) -> &str {
    if is_session_id(session) { session } else { "-" }
}

impl Sessions {
    pub fn new(state_dir: &Path, cli: &str) -> Self {
        Self {
            dir: state_dir.join(format!("{cli}-sessions")),
        }
    }

    pub fn runs_dir(&self) -> PathBuf {
        self.dir.join("runs")
    }

    fn file(&self, session: &str) -> Option<PathBuf> {
        is_session_id(session).then(|| self.dir.join(format!("{session}.json")))
    }

    pub fn get(&self, session: &str) -> Option<Binding> {
        self.try_get(session).ok().flatten()
    }

    pub(crate) fn try_get(&self, session: &str) -> io::Result<Option<Binding>> {
        let Some(path) = self.file(session) else {
            return Ok(None);
        };
        match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(io::Error::other),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Records that `session` now runs on `account`. Re-binding to the same account keeps its start time.
    pub fn bind(&self, session: &str, account: &AccountId, now: i64) -> io::Result<()> {
        let (old, run) = (self.get(session), RunId::new());
        self.bind_after(old, session, account, now, (run, LastRun::default()), true)
    }

    /// Records that a run, which can be `new` to the file, has `session` on `account`, after the `old` record.
    fn bind_after(
        &self,
        old: Option<Binding>,
        session: &str,
        account: &AccountId,
        now: i64,
        (run, last_run): (RunId, LastRun),
        new: bool,
    ) -> io::Result<()> {
        let Some(target) = self.file(session) else {
            return Ok(());
        };
        let (bound_at, moves) = match &old {
            Some(old) if &old.account == account => (old.bound_at, old.moves),
            Some(old) => (now, old.moves.wrapping_add(1)),
            None => (now, 0),
        };
        let runs = old.as_ref().map_or(0, |old| old.runs);
        let runs = runs.saturating_add(u32::from(new));
        let (last_run_by, last_run) = match old {
            Some(old) if old.last_run_by > run => (old.last_run_by, old.last_run),
            _ => (run, last_run),
        };
        self.save(
            session,
            &target,
            &Binding {
                account: account.clone(),
                bound_at,
                seen_at: now,
                moves,
                last_run,
                last_run_by,
                runs,
            },
        )
    }

    /// The home of `session`, for a run that starts now.
    pub fn home(&self, session: &str) -> Home {
        self.home_from_known(session, self.get(session))
    }

    /// A [`Home`] seeded with a previously snapshotted binding, for a run that spans commands.
    pub fn home_from_known(&self, session: &str, known: Option<Binding>) -> Home {
        Home {
            sessions: self.clone(),
            session: session.to_owned(),
            run: RunId::new(),
            known,
            last_run: LastRun::default(),
            replaced: None,
            served: false,
            failed: false,
        }
    }

    /// Waits for this CLI's other picks, then starts one.
    pub fn pick(&self, now: i64) -> Picking<'_> {
        let lock = self
            .lock_picks()
            .inspect_err(|error| eprintln!("harness-switch: cannot lock the account pick: {error}"))
            .ok();
        Picking {
            recent_starts: self.recent_starts(now),
            pending_until: self.pending_until(now),
            sessions: self,
            _lock: lock,
        }
    }

    /// The operating system releases the lock when its holder dies, so a crashed wrapper never keeps others waiting.
    pub(crate) fn lock_picks(&self) -> io::Result<fs::File> {
        fs::create_dir_all(&self.dir)?;
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.dir.join(".pick.lock"))?;
        file.lock()?;
        Ok(file)
    }

    /// Per account: sessions started in the last [`STORM_WINDOW`], with those that have yet to get a prompt.
    pub fn recent_starts(&self, now: i64) -> BTreeMap<AccountId, u32> {
        let mut counts = BTreeMap::new();
        for account in self.counting_starts(now).into_values() {
            *counts.entry(account).or_insert(0) += 1;
        }
        counts
    }

    /// Per account: until when a start there without a prompt counts.
    pub fn pending_until(&self, now: i64) -> BTreeMap<AccountId, i64> {
        let mut latest = BTreeMap::new();
        for start in self.pending(now) {
            let until = latest.entry(start.account).or_insert(0);
            *until = start.at.saturating_add(PENDING_WINDOW).max(*until);
        }
        latest
    }

    /// The account of each start that counts now, by the start's id. A start that gets its prompt meanwhile has a marker of
    /// each kind for a moment, and the new one can still be empty. So the pending ones are read first and win.
    fn counting_starts(&self, now: i64) -> BTreeMap<String, AccountId> {
        let pending = self.pending(now).into_iter();
        let mut starts: BTreeMap<_, _> = pending.map(|it| (it.id, it.account)).collect();
        let Ok(entries) = fs::read_dir(self.dir.join("starts")) else {
            return starts;
        };
        for path in entries.filter_map(Result::ok).map(|entry| entry.path()) {
            match marked(&path) {
                Some((at, id)) if now - at < STORM_WINDOW => {
                    if let Ok(account) = fs::read_to_string(&path) {
                        let account = AccountId::new(account.trim());
                        starts.entry(id).or_insert(account);
                    }
                }
                _ => {
                    let _ = fs::remove_file(path);
                }
            }
        }
        starts
    }

    /// The starts that have yet to get a prompt and still count. Removes the markers that wrappers left behind.
    fn pending(&self, now: i64) -> Vec<Pending> {
        let Ok(entries) = fs::read_dir(self.dir.join("pending")) else {
            return Vec::new();
        };
        let paths = entries.filter_map(Result::ok).map(|entry| entry.path());
        paths
            .filter_map(|path| {
                let (at, id) = marked(&path)?;
                let recent = now - at < PENDING_WINDOW;
                let left_behind = fs::File::open(&path).ok()?.try_lock().is_ok();
                // A recent one can be so new that its wrapper has yet to lock it.
                if left_behind && !recent {
                    let _ = fs::remove_file(&path);
                }
                if left_behind || !recent {
                    return None;
                }
                let text = fs::read_to_string(&path).ok()?;
                let mut lines = text.lines();
                Some(Pending {
                    id,
                    account: AccountId::new(lines.next()?),
                    at,
                    primes: lines.next() == Some("prime"),
                })
            })
            .collect()
    }

    fn mark_pending(
        &self,
        id: &str,
        account: &AccountId,
        primes: bool,
        now: i64,
    ) -> io::Result<(PathBuf, fs::File)> {
        let dir = self.dir.join("pending");
        fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{now}-{id}"));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        let prime = if primes { "\nprime" } else { "" };
        file.write_all(format!("{account}{prime}").as_bytes())?;
        file.lock_shared()?;
        Ok((path, file))
    }

    /// Records one session start on `account`, for storm control.
    fn started(&self, id: &str, account: &AccountId, now: i64) -> io::Result<()> {
        let dir = self.dir.join("starts");
        fs::create_dir_all(&dir)?;
        fs::write(dir.join(format!("{now}-{id}")), account.as_str())
    }

    fn claim_prime(&self, account: &AccountId, now: i64) -> io::Result<bool> {
        let dir = self.dir.join("primes");
        fs::create_dir_all(&dir)?;
        let claim = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join(format!("{}.prime", now.div_euclid(PRIME_SPACING))));
        match claim {
            Ok(mut file) => file.write_all(account.as_str().as_bytes()).map(|()| true),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub fn primes(&self, now: i64) -> Primes {
        let mut primes = Primes {
            accounts: BTreeMap::new(),
            slot_free: true,
        };
        let minute = now.div_euclid(PRIME_SPACING);
        for pending in self.pending(now).into_iter().filter(|it| it.primes) {
            let slot = pending.at.div_euclid(PRIME_SPACING);
            primes.slot_free &= slot != minute;
            primes
                .accounts
                .insert(pending.account, slot * PRIME_SPACING);
        }
        let Ok(entries) = fs::read_dir(self.dir.join("primes")) else {
            return primes;
        };
        for path in entries.filter_map(Result::ok).map(|entry| entry.path()) {
            let slot = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(|stem| stem.parse::<i64>().ok());
            let at = slot.map(|slot| slot * PRIME_SPACING);
            match at {
                Some(at) if now - at < PRIME_COOLDOWN => {
                    primes.slot_free &= slot != Some(minute);
                    if let Ok(account) = fs::read_to_string(&path)
                        && !account.trim().is_empty()
                    {
                        let latest = primes
                            .accounts
                            .entry(AccountId::new(account.trim()))
                            .or_insert(at);
                        *latest = (*latest).max(at);
                    }
                }
                _ => {
                    let _ = fs::remove_file(path);
                }
            }
        }
        primes
    }

    fn save(&self, session: &str, target: &Path, binding: &Binding) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let temp = self
            .dir
            .join(format!(".{session}.{}.tmp", std::process::id()));
        fs::write(
            &temp,
            serde_json::to_vec(binding).map_err(io::Error::other)?,
        )?;
        fs::rename(&temp, target).inspect_err(|_| {
            let _ = fs::remove_file(&temp);
        })
    }

    fn all(&self) -> Vec<(PathBuf, Binding)> {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .filter_map(|path| {
                let binding = serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
                Some((path, binding))
            })
            .collect()
    }

    /// Per account: active remote runs whose TTL has not expired and that have not ended.
    pub fn active_runs(&self, now: i64) -> BTreeMap<AccountId, u32> {
        let mut counts = BTreeMap::new();
        for run in crate::remote::active_run_records(self, now) {
            *counts.entry(run.account).or_insert(0) += 1;
        }
        counts
    }

    /// Per account: sessions seen within the last `period` seconds plus active remote runs, deduplicated on
    /// `(account, session)` when a remote run shares a bound session.
    pub fn active(&self, now: i64, period: i64) -> BTreeMap<AccountId, u32> {
        let mut counts = BTreeMap::new();
        let mut seen = BTreeSet::new();
        for (path, binding) in self.all() {
            if now - binding.seen_at < period {
                if let Some(session) = path.file_stem().and_then(|stem| stem.to_str()) {
                    seen.insert((binding.account.clone(), session.to_owned()));
                }
                *counts.entry(binding.account).or_insert(0) += 1;
            }
        }
        for run in crate::remote::active_run_records(self, now) {
            if let Some(session) = run.session
                && !seen.insert((run.account.clone(), session))
            {
                continue;
            }
            *counts.entry(run.account).or_insert(0) += 1;
        }
        counts
    }

    /// Deletes bindings older than [`REMEMBERED`], at most once in [`SWEEP_SPACING`], so the folder stays bounded and few
    /// launches read all of it. A binding another process refreshed meanwhile is kept.
    pub fn sweep(&self, now: i64) {
        let marker = self.dir.join(".swept");
        let last = fs::read_to_string(&marker)
            .ok()
            .and_then(|at| at.parse::<i64>().ok());
        if last.is_some_and(|at| (0..SWEEP_SPACING).contains(&(now - at))) {
            return;
        }
        // Without the marker every launch would sweep. This fails too when there is no folder yet, so nothing to sweep.
        if fs::write(&marker, now.to_string()).is_err() {
            return;
        }
        let old = |binding: &Binding| now - binding.seen_at > REMEMBERED;
        for (path, _) in self.all().iter().filter(|(_, binding)| old(binding)) {
            let again = fs::read(path)
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok());
            if again.as_ref().is_none_or(old) {
                let _ = fs::remove_file(path);
            }
        }
    }
}

impl Home {
    pub fn session(&self) -> &str {
        &self.session
    }

    /// Whether a run on `account` is away from the session's home.
    pub fn is_not(&self, account: &AccountId) -> bool {
        let known = self.known.as_ref();
        known.is_some_and(|known| &known.account != account)
    }

    /// The session runs on `account`, which has `served` it or not. That refreshes the home, makes `account` the home of a
    /// session without one, and moves the session there once `account` has served it. A session that another run has moved
    /// since stays where it is now, also when it is back on the home known here. A file that cannot be written costs at most
    /// a move to another account, so the CLI goes on.
    pub fn ran_on(&mut self, account: &AccountId, served: bool) {
        self.served |= served;
        self.failed &= !served;
        if self.failed {
            return;
        }
        if self.is_not(account) && !served {
            return self.leave_word();
        }
        let _lock = self.sessions.lock_picks();
        self.ran_on_inner(account);
    }

    /// Like [`Home::ran_on`], when the caller already holds `.pick.lock`.
    pub(crate) fn ran_on_locked(&mut self, account: &AccountId, served: bool) {
        self.served |= served;
        self.failed &= !served;
        if self.failed {
            return;
        }
        if self.is_not(account) && !served {
            return self.leave_word_locked();
        }
        self.ran_on_inner(account);
    }

    fn ran_on_inner(&mut self, account: &AccountId) {
        let now = self.sessions.get(&self.session);
        if let Some(now) = &now
            && &now.account != account
            && !self
                .known
                .as_ref()
                .is_some_and(|known| now.continues(known))
        {
            return;
        }
        let before = now
            .as_ref()
            .map(|now| (now.last_run_by, now.last_run.clone()));
        let new = self.replaced.is_none();
        let word = (self.run, self.last_run.clone());
        let bound = self
            .sessions
            .bind_after(now, &self.session, account, clock::now(), word, new);
        if new && bound.is_ok() {
            self.replaced = Some(before.unwrap_or_default());
        }
        self.wrote(bound);
    }

    /// Writes only `last_run`, for a run that leaves the session where it lives. A run that began later may have left
    /// something too, and that stays.
    pub fn leave_word(&mut self) {
        let news = |known: &Binding| known.last_run != self.last_run;
        if !self.known.as_ref().is_some_and(news) {
            return;
        }
        let _lock = self.sessions.lock_picks();
        self.leave_word_inner();
    }

    /// Like [`Home::leave_word`], when the caller already holds `.pick.lock`.
    pub(crate) fn leave_word_locked(&mut self) {
        let news = |known: &Binding| known.last_run != self.last_run;
        if !self.known.as_ref().is_some_and(news) {
            return;
        }
        self.leave_word_inner();
    }

    fn leave_word_inner(&mut self) {
        let now = self.sessions.get(&self.session);
        let known = self.known.as_ref();
        if let Some((now, known)) = now.zip(known)
            && now.continues(known)
            && now.last_run_by <= self.run
            && let Some(target) = self.sessions.file(&self.session)
        {
            let binding = Binding {
                last_run: self.last_run.clone(),
                last_run_by: self.run,
                ..now
            };
            let saved = self.sessions.save(&self.session, &target, &binding);
            self.wrote(saved);
        }
    }

    fn wrote(&mut self, written: io::Result<()>) {
        match written {
            Ok(()) => self.known = self.sessions.get(&self.session),
            Err(error) => eprintln!("harness-switch: cannot record the session: {error}"),
        }
    }

    /// The account that has the session failed a prompt and showed no work of the model. If no account has served the session in
    /// this run, what the run wrote goes, as if it never ran. So a new session has no home until an account serves it.
    pub fn failed(&mut self) {
        if !self.served {
            self.never_ran();
            self.failed = true;
        }
    }

    /// The run could not be started after all, so what it wrote goes. Without another run the session has no home yet.
    pub fn never_ran(&mut self) {
        let _lock = self.sessions.lock_picks();
        let Some(before) = self.replaced.take() else {
            return;
        };
        let now = self.sessions.get(&self.session);
        let Some((mut now, target)) = now.zip(self.sessions.file(&self.session)) else {
            return;
        };
        now.runs = now.runs.saturating_sub(1);
        if now.runs == 0 {
            self.known = None;
            let _ = fs::remove_file(target);
            return;
        }
        if now.last_run_by == self.run {
            (now.last_run_by, now.last_run) = before;
        }
        // `known` stays, so a session that another run has moved since is still told apart.
        if let Err(error) = self.sessions.save(&self.session, &target, &now) {
            eprintln!("harness-switch: cannot record the session: {error}");
        }
    }
}

/// When a marker was made and its start's id.
fn marked(marker: &Path) -> Option<(i64, String)> {
    let (at, id) = marker.file_name()?.to_str()?.split_once('-')?;
    Some((at.parse().ok()?, id.to_owned()))
}

fn unique_start_id() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.subsec_nanos());
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{}-{nanos}-{seq}.start", std::process::id())
}

impl Picking<'_> {
    /// Records a start on `account`, which `primes` it or not. It is pending so far.
    pub fn start(&self, store: &Store, account: &AccountId, primes: bool, now: i64) -> Start {
        let id = unique_start_id();
        let marker = self.sessions.mark_pending(&id, account, primes, now);
        Start {
            sessions: self.sessions.clone(),
            store: store.clone(),
            id,
            account: account.clone(),
            at: now,
            primes,
            prompted: false,
            marker: marker.inspect_err(not_recorded).ok(),
        }
    }

    /// Records a remote start directly in `starts/`, claims a prime slot if `primes`, and tests an unpaid account.
    pub(crate) fn record_started(
        &self,
        store: &Store,
        account: &AccountId,
        primes: bool,
        now: i64,
    ) {
        let id = unique_start_id();
        if let Err(error) = self.sessions.started(&id, account, now) {
            not_recorded(&error);
        }
        if primes && let Err(error) = self.sessions.claim_prime(account, now) {
            eprintln!("harness-switch: cannot record the priming pick: {error}");
        }
        if let Err(error) = store.test_unpaid(account, now) {
            eprintln!("harness-switch: cannot record the test of an unpaid account: {error}");
        }
    }
}

fn not_recorded(error: &io::Error) {
    eprintln!("harness-switch: cannot record the session start: {error}");
}

impl Start {
    /// The CLI got a prompt. The first one makes the start count from now on, keeps its prime and tests an unpaid account.
    pub fn prompted(&mut self, now: i64) {
        if std::mem::replace(&mut self.prompted, true) {
            return;
        }
        if let Err(error) = self.sessions.started(&self.id, &self.account, now) {
            not_recorded(&error);
        }
        if self.primes
            && let Err(error) = self.sessions.claim_prime(&self.account, self.at)
        {
            eprintln!("harness-switch: cannot record the priming pick: {error}");
        }
        // Before the pending marker goes, so that a pick sees one of them.
        if let Err(error) = self.store.test_unpaid(&self.account, now) {
            eprintln!("harness-switch: cannot record the test of an unpaid account: {error}");
        }
        self.unmark();
    }

    pub fn pending(&self) -> bool {
        !self.prompted
    }

    /// Without a prompt so far, it does not count in the next pick. A prompt still makes it count.
    pub fn withdraw(&mut self) {
        self.unmark();
    }

    /// The account it was to prime, while it has no prompt.
    pub fn unused_prime(&self) -> Option<&AccountId> {
        (self.primes && self.pending()).then_some(&self.account)
    }

    fn unmark(&mut self) {
        if let Some((path, file)) = self.marker.take() {
            drop(file);
            let _ = fs::remove_file(path);
        }
    }
}

impl Drop for Start {
    fn drop(&mut self) {
        self.unmark();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Primes {
    pub accounts: BTreeMap<AccountId, i64>,
    pub slot_free: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch::Scratch;

    const S1: &str = "0b8f6a52-3d7e-4a19-8c24-6f1e9d7b5a30";
    const S2: &str = "1c9f7b63-4e8f-4b2a-9d35-7a2f0e8c6b41";

    fn scratch(name: &str) -> (Scratch, Sessions) {
        let dir = Scratch::new(&format!("sessions-{name}"));
        let sessions = Sessions::new(&dir, "claude");
        (dir, sessions)
    }

    #[test]
    fn a_binding_keeps_its_start_on_the_same_account_and_restarts_on_another() {
        let (_dir, sessions) = scratch("bind");
        let (a, b) = (AccountId::new("a"), AccountId::new("b"));
        sessions.bind(S1, &a, 10).expect("bind");
        sessions.bind(S1, &a, 20).expect("rebind");
        sessions.bind(S1, &a, 30).expect("activity");
        let bound = sessions.get(S1).expect("a home");
        assert_eq!((bound.account, bound.last_run), (a, LastRun::default()));
        assert_eq!((bound.bound_at, bound.seen_at, bound.moves), (10, 30, 0));
        sessions.bind(S1, &b, 40).expect("move");
        let moved = sessions.get(S1).expect("a home");
        assert_eq!((moved.bound_at, moved.moves), (40, 1));
    }

    #[test]
    fn a_run_away_from_home_moves_the_session_only_once_it_was_served() {
        let (_dir, sessions) = scratch("away");
        let (a, b) = (AccountId::new("a"), AccountId::new("b"));
        let on_file = || sessions.get(S1).map(|binding| binding.account);
        sessions.bind(S1, &a, 10).expect("bind");
        let mut run = sessions.home(S1);
        run.ran_on(&b, false);
        assert_eq!((on_file().as_ref(), run.is_not(&b)), (Some(&a), true));
        run.ran_on(&b, true);
        assert_eq!((on_file().as_ref(), run.is_not(&b)), (Some(&b), false));
    }

    #[test]
    fn a_run_leaves_the_session_where_another_run_took_it_meanwhile() {
        let (_dir, sessions) = scratch("meanwhile");
        let [a, b, c] = ["a", "b", "c"].map(AccountId::new);
        let on_file = || sessions.get(S1).map(|binding| binding.account);
        sessions.bind(S1, &a, 10).expect("bind");
        let (mut at_home, mut away) = (sessions.home(S1), sessions.home(S1));
        sessions.home(S1).ran_on(&c, true);
        away.ran_on(&b, true);
        assert_eq!(on_file().as_ref(), Some(&c));
        at_home.ran_on(&a, true);
        assert_eq!(on_file().as_ref(), Some(&c));
    }

    #[test]
    fn a_late_answer_leaves_a_session_that_went_away_and_came_back() {
        let (_dir, sessions) = scratch("back");
        let [a, b, c] = ["a", "b", "c"].map(AccountId::new);
        let on_file = || sessions.get(S1).expect("a home").account;
        sessions.bind(S1, &a, 10).expect("bind");
        let (mut failed, mut answered) = (sessions.home(S1), sessions.home(S1));
        // Within one second, so no time tells the two stays on `a` apart.
        sessions.bind(S1, &c, 10).expect("move");
        sessions.bind(S1, &a, 10).expect("move back");
        failed.ran_on(&b, false);
        assert_eq!(on_file(), a);
        answered.ran_on(&b, true);
        assert_eq!(on_file(), a);
        answered.ran_on(&b, true);
        assert_eq!(on_file(), a);
        sessions.home(S1).ran_on(&b, true);
        assert_eq!(on_file(), b);
    }

    #[test]
    fn activity_on_the_home_does_not_stop_a_move() {
        let (_dir, sessions) = scratch("activity");
        let (a, b) = (AccountId::new("a"), AccountId::new("b"));
        sessions.bind(S1, &a, 10).expect("bind");
        let mut away = sessions.home(S1);
        sessions.bind(S1, &a, 20).expect("activity");
        away.ran_on(&b, true);
        assert_eq!(sessions.get(S1).expect("a home").account, b);
    }

    #[test]
    fn a_file_of_an_older_version_follows_the_same_rules() {
        const OLD: &str = r#"{"account":"a","bound_at":10,"seen_at":20}"#;
        let [a, b, c] = ["a", "b", "c"].map(AccountId::new);
        for (between, home) in [(vec![], &b), (vec![&a], &b), (vec![&c, &a], &a)] {
            let (_dir, sessions) = scratch("older");
            fs::create_dir_all(&sessions.dir).expect("folder");
            fs::write(sessions.file(S1).expect("file"), OLD).expect("old file");
            let mut away = sessions.home(S1);
            assert_eq!(away.known.as_ref().map(|known| &known.account), Some(&a));
            for account in &between {
                sessions.bind(S1, account, 10).expect("bind");
            }
            away.ran_on(&b, true);
            assert_eq!(
                &sessions.get(S1).expect("a home").account,
                home,
                "{between:?}"
            );
        }
    }

    #[test]
    fn a_first_run_that_never_ran_takes_back_only_its_own_record() {
        let (_dir, sessions) = scratch("never");
        let (a, b) = (AccountId::new("a"), AccountId::new("b"));
        let mut run = sessions.home(S1);
        run.ran_on(&a, false);
        assert!(sessions.get(S1).is_some());
        run.never_ran();
        assert_eq!(sessions.get(S1), None);
        run.ran_on(&a, false);
        sessions.bind(S1, &b, 50).expect("another run");
        run.never_ran();
        assert_eq!(sessions.get(S1).map(|binding| binding.account), Some(b));
    }

    #[test]
    fn a_new_session_whose_prompt_failed_has_no_home_until_an_account_serves_it() {
        let (_dir, sessions) = scratch("failed-new");
        let [a, b, c] = ["a", "b", "c"].map(AccountId::new);
        let on_file = || sessions.get(S1).map(|binding| binding.account);
        let mut run = sessions.home(S1);
        run.ran_on(&a, false);
        assert_eq!(on_file().as_ref(), Some(&a));
        for (failures, account) in [(1, &a), (2, &b)] {
            run.failed();
            run.ran_on(account, false);
            assert_eq!(on_file(), None, "after {failures} failed");
        }
        run.ran_on(&b, true);
        assert_eq!(on_file().as_ref(), Some(&b));
        // An account has served it by now, so no later failure takes the record back.
        for (failures, account) in [(1, &b), (2, &c)] {
            run.ran_on(account, false);
            run.failed();
            assert_eq!(on_file().as_ref(), Some(&b), "after {failures} failed");
        }
    }

    #[test]
    fn a_failed_prompt_leaves_the_home_that_the_session_had() {
        let (_dir, sessions) = scratch("failed-home");
        let [a, b, c] = ["a", "b", "c"].map(AccountId::new);
        let on_file = || sessions.get(S1).expect("a home");
        sessions.bind(S1, &a, 10).expect("bind");
        let before = on_file();
        for (account, moved) in [(&a, false), (&b, false), (&a, true)] {
            let mut run = sessions.home(S1);
            run.ran_on(account, false);
            if moved {
                sessions.bind(S1, &c, 20).expect("another run moves it");
            }
            run.failed();
            run.ran_on(account, false);
            let home = on_file();
            assert_eq!(&home.account, if moved { &c } else { &a });
            assert_eq!(home.runs, before.runs + u32::from(moved), "moved: {moved}");
            // Its late answer does not take the session back.
            if moved {
                run.ran_on(account, true);
                assert_eq!(on_file().account, c);
            }
        }
        let mut run = sessions.home(S1);
        run.ran_on(&b, false);
        run.failed();
        run.ran_on(&b, true);
        assert_eq!(on_file().account, b);
    }

    /// What a run on `a` leaves whose output nobody read.
    fn word(model: &str) -> LastRun {
        let unread = Unread {
            account: AccountId::new("a"),
            since: 7,
        };
        LastRun {
            model: Some(model.to_owned()),
            unread: Some(unread),
        }
    }

    #[test]
    fn a_run_that_ends_late_leaves_the_word_of_one_that_began_after_it() {
        let a = AccountId::new("a");
        for late in [LastRun::default(), word("old")] {
            let (_dir, sessions) = scratch("late-word");
            let on_file = || sessions.get(S1).expect("a home").last_run;
            sessions.bind(S1, &a, 10).expect("bind");
            let (mut older, mut newer) = (sessions.home(S1), sessions.home(S1));
            older.last_run = late;
            older.ran_on(&a, false);
            newer.last_run = word("new");
            newer.ran_on(&a, false);
            assert_eq!(on_file(), word("new"));

            older.ran_on(&a, true);
            assert_eq!(
                on_file(),
                word("new"),
                "activity after {:?}",
                older.last_run
            );
            older.last_run.model = Some("older".to_owned());
            older.leave_word();
            assert_eq!(on_file(), word("new"), "only a word");

            newer.last_run = LastRun::default();
            newer.ran_on(&a, true);
            assert_eq!(on_file(), LastRun::default(), "its own to take back");
            older.ran_on(&a, true);
            assert_eq!(on_file(), LastRun::default(), "and nothing left is news");

            let mut next = sessions.home(S1);
            next.last_run = word("next");
            next.leave_word();
            assert_eq!(on_file(), word("next"));
        }
    }

    #[test]
    fn a_move_leaves_the_word_of_a_run_that_began_after_it() {
        let (a, b) = (AccountId::new("a"), AccountId::new("b"));
        for moves_last in [false, true] {
            let (_dir, sessions) = scratch("moved-word");
            sessions.bind(S1, &a, 10).expect("bind");
            let mut runs = [sessions.home(S1), sessions.home(S1)];
            let (away, at_home) = (usize::from(moves_last), usize::from(!moves_last));
            runs[at_home].last_run = word("home");
            runs[at_home].ran_on(&a, false);
            runs[away].last_run = word("away");
            runs[away].ran_on(&b, true);
            let moved = sessions.get(S1).expect("a home");
            let said = word(if moves_last { "away" } else { "home" });
            assert_eq!((moved.account, moved.moves), (b.clone(), 1));
            assert_eq!(moved.last_run, said, "moves last: {moves_last}");
        }
    }

    /// Two first runs of one session on one account, within one second. Whichever began first or wrote first, the one that
    /// cannot start leaves what the other one wrote.
    #[test]
    fn a_first_run_that_never_ran_leaves_the_record_of_another_first_run() {
        let a = AccountId::new("a");
        for (failed, writes) in [
            (0, &[0, 1][..]),
            (0, &[1, 0]),
            (0, &[0, 1, 0]),
            (1, &[0, 1]),
            (1, &[1, 0]),
        ] {
            let (_dir, sessions) = scratch("never-other");
            let mut runs = [sessions.home(S1), sessions.home(S1)];
            for &run in writes {
                runs[run].ran_on(&a, false);
            }
            runs[failed].never_ran();
            let case = format!("run {failed} failed after the writes of {writes:?}");
            assert!(sessions.get(S1).is_some(), "{case}");
            runs[1 - failed].last_run = word("ran");
            runs[1 - failed].ran_on(&a, true);
            let left = sessions.get(S1).expect("a home").last_run;
            assert_eq!(left, word("ran"), "{case}");
        }
    }

    /// The second run can begin before the first one writes, or find what that one wrote.
    #[test]
    fn a_session_has_no_home_once_no_run_of_it_could_start() {
        let a = AccountId::new("a");
        for (finds, first_to_fail) in [(false, 0), (false, 1), (true, 0), (true, 1)] {
            let (_dir, sessions) = scratch("none-started");
            let mut runs = [sessions.home(S1), sessions.home(S1)];
            runs[0].last_run = word("0");
            runs[0].ran_on(&a, false);
            runs[0].ran_on(&a, false);
            if finds {
                runs[1] = sessions.home(S1);
            }
            runs[1].last_run = word("1");
            runs[1].ran_on(&a, false);
            runs[first_to_fail].never_ran();
            let left = sessions.get(S1).expect("the other one may run");
            assert_eq!(left.last_run, word(["1", "0"][first_to_fail]));
            runs[1 - first_to_fail].never_ran();
            assert_eq!(sessions.get(S1), None, "{finds} {first_to_fail}");
        }
    }

    /// Files of older versions say neither how many runs there were nor which one left the word.
    #[test]
    fn a_run_that_never_ran_leaves_a_home_as_it_was() {
        let a = AccountId::new("a");
        let (_dir, sessions) = scratch("never-known");
        sessions.bind(S1, &a, 10).expect("bind");
        let file = sessions.file(S1).expect("a file");
        fs::write(
            &file,
            r#"{"account":"a","bound_at":10,"seen_at":20,"last_run":{"model":"m"}}"#,
        )
        .expect("an old file");
        let old = sessions.get(S1).expect("a home");
        assert_eq!((old.runs, old.last_run.model.as_deref()), (1, Some("m")));
        for _ in 0..2 {
            let mut run = sessions.home(S1);
            run.last_run = word("new");
            run.ran_on(&a, false);
            assert_eq!(sessions.get(S1).expect("a home").last_run, word("new"));
            run.never_ran();
            let left = sessions.get(S1).expect("a home");
            let seen_at = old.seen_at;
            assert_eq!(Binding { seen_at, ..left }, old);
        }
    }

    #[test]
    fn ids_that_are_not_uuids_are_never_stored() {
        let (_dir, sessions) = scratch("ids");
        sessions
            .bind("../../escape", &AccountId::new("a"), 1)
            .expect("ignored");
        assert_eq!(sessions.get("../../escape"), None);
        assert!(!sessions.dir.exists());
    }

    fn store(sessions: &Sessions) -> Store {
        Store::new(&sessions.dir, "claude")
    }

    #[test]
    fn starts_count_for_a_minute_and_sessions_for_the_period_asked() {
        let (_dir, sessions) = scratch("counts");
        let a = AccountId::new("a");
        sessions.bind(S1, &a, 1_000).expect("bind");
        let start = |now| {
            let mut start = sessions.pick(now).start(&store(&sessions), &a, false, now);
            start.prompted(now);
        };
        start(1_000);
        sessions.bind(S2, &a, 1_050).expect("bind");
        start(1_050);
        assert_eq!(sessions.recent_starts(1_070)[&a], 1);
        assert_eq!(sessions.active(1_070, 3_600)[&a], 2);
        assert_eq!(sessions.active(1_000 + 3_601, 3_600)[&a], 1);
        assert_eq!(sessions.active(1_070, 0), BTreeMap::new());
        assert!(sessions.get(S1).is_some(), "counting deletes nothing");
    }

    #[test]
    fn a_sweep_deletes_only_what_is_past_a_month_and_runs_once_a_day() {
        let (_dir, sessions) = scratch("sweep");
        let a = AccountId::new("a");
        sessions.sweep(0);
        assert!(!sessions.dir.exists(), "nothing to sweep");
        sessions.bind(S1, &a, 0).expect("bind");
        sessions.bind(S2, &a, 1).expect("bind");
        sessions.sweep(REMEMBERED + 1);
        assert_eq!(sessions.get(S1), None);
        assert!(sessions.get(S2).is_some(), "a month old, not older");
        sessions.sweep(REMEMBERED + SWEEP_SPACING);
        assert!(sessions.get(S2).is_some(), "swept within the day");
        sessions.sweep(REMEMBERED + 1 + SWEEP_SPACING);
        assert_eq!(sessions.get(S2), None);
    }

    #[test]
    fn only_one_start_per_minute_primes_and_old_claims_expire() {
        let (_dir, sessions) = scratch("primes");
        let (a, b) = (AccountId::new("a"), AccountId::new("b"));
        assert!(sessions.claim_prime(&a, 6_000).expect("claim"));
        assert!(
            !sessions.claim_prime(&b, 6_030).expect("claim"),
            "the burst's second start does not prime"
        );
        let now = sessions.primes(6_030);
        assert_eq!(now.accounts, [(a.clone(), 6_000)].into());
        assert!(!now.slot_free);
        assert!(sessions.claim_prime(&b, 6_060).expect("next minute"));
        let later = sessions.primes(6_000 + PRIME_COOLDOWN);
        assert_eq!(later.accounts, [(b, 6_060)].into(), "a's claim expired");
        assert!(later.slot_free);
    }

    #[test]
    fn a_start_counts_for_a_short_while_without_a_prompt_and_anew_from_its_first_one() {
        let (_dir, sessions) = scratch("pending");
        let a = AccountId::new("a");
        let counted = |now| {
            let starts = sessions.recent_starts(now);
            starts.get(&a).copied().unwrap_or(0)
        };
        let mut start = sessions
            .pick(6_000)
            .start(&store(&sessions), &a, true, 6_000);
        assert_eq!(counted(6_014), 1);
        assert_eq!(sessions.primes(6_014).accounts, [(a.clone(), 6_000)].into());
        assert!(!sessions.primes(6_014).slot_free);
        assert_eq!(counted(6_015), 0);
        assert_eq!(sessions.primes(6_015).accounts, [].into());
        start.prompted(6_100);
        start.prompted(6_150);
        assert_eq!(counted(6_159), 1);
        assert_eq!(counted(6_160), 0, "only the first prompt counts");
        drop(start);
        assert_eq!(sessions.primes(6_160).accounts, [(a, 6_000)].into());
    }

    #[test]
    fn a_start_counts_once_for_its_account_while_its_prompt_is_being_recorded() {
        let (_dir, sessions) = scratch("recording");
        let a = AccountId::new("a");
        let start = sessions
            .pick(6_000)
            .start(&store(&sessions), &a, false, 6_000);
        let counted = || sessions.recent_starts(6_001)[&a];
        for written in ["", "a"] {
            sessions
                .started(&start.id, &AccountId::new(written), 6_001)
                .expect("the marker, before and after it has its text");
            assert_eq!(counted(), 1, "{written:?}");
        }
    }

    #[test]
    fn the_marker_a_killed_wrapper_left_counts_nothing_and_is_removed() {
        let (_dir, sessions) = scratch("left-behind");
        let a = AccountId::new("a");
        let mut start = sessions
            .pick(6_000)
            .start(&store(&sessions), &a, true, 6_000);
        let (path, file) = start.marker.take().expect("a marker");
        drop(file);
        // A process that another test starts has our open file, and so the lock, until its own program runs.
        let soon = |is_so: &dyn Fn() -> bool| {
            (0..1000).any(|_| {
                std::thread::sleep(std::time::Duration::from_millis(1));
                is_so()
            })
        };
        assert!(soon(&|| !sessions.recent_starts(6_001).contains_key(&a)));
        assert!(soon(&|| sessions.primes(6_001).accounts.is_empty()));
        assert!(path.exists(), "its wrapper may be about to lock it");
        assert!(soon(&|| {
            sessions.recent_starts(6_015);
            !path.exists()
        }));
    }
}
