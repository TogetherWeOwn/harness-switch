//! Which account each session runs on, so the next launch of the same session lands where its prompt cache is.
//!
//! One small JSON file per session in `<state>/<cli>-sessions/<session-id>.json`:
//! `{"account":"a","bound_at":1796700000,"seen_at":1796700300}`. Only session ids that are UUIDs are stored, so a
//! file name never holds anything else. Files are replaced by rename, like the usage files.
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
//! start at once each see the others' picks.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::clock;
use crate::store::Store;
use crate::usage::AccountId;

pub const STORM_WINDOW: i64 = 60;

pub const PRIME_SPACING: i64 = 60;

pub const PRIME_COOLDOWN: i64 = 3600;

/// How long a start without a prompt counts. Of 3,501 Claude Code starts that got one, 3,496 had it within this time.
pub const PENDING_WINDOW: i64 = 15;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Binding {
    pub account: AccountId,
    /// When the session started on this account.
    pub bound_at: i64,
    /// The session's latest activity there, such as a usage reading or the end of a turn.
    pub seen_at: i64,
}

#[derive(Clone)]
pub struct Sessions {
    dir: PathBuf,
}

/// One account pick, holding the CLI's pick lock from before the census was read until it drops. Only a pick can
/// record a start, so no pick leaves the lock out.
pub struct Picking<'a> {
    pub census: BTreeMap<AccountId, Census>,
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

    fn file(&self, session: &str) -> Option<PathBuf> {
        is_session_id(session).then(|| self.dir.join(format!("{session}.json")))
    }

    pub fn get(&self, session: &str) -> Option<Binding> {
        let bytes = fs::read(self.file(session)?).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Records that `session` now runs on `account`. Re-binding to the same account keeps its start time.
    pub fn bind(&self, session: &str, account: &AccountId, now: i64) -> io::Result<()> {
        let Some(target) = self.file(session) else {
            return Ok(());
        };
        let bound_at = match self.get(session) {
            Some(old) if &old.account == account => old.bound_at,
            _ => now,
        };
        self.save(
            session,
            &target,
            &Binding {
                account: account.clone(),
                bound_at,
                seen_at: now,
            },
        )
    }

    /// Binds `session` now. A binding that cannot be written costs at most a prompt cache, so the CLI goes on.
    pub fn bind_or_warn(&self, session: &str, account: &AccountId) {
        if let Err(error) = self.bind(session, account, clock::now()) {
            eprintln!("harness-switch: cannot record the session: {error}");
        }
    }

    /// Puts back the binding that `session` had `before` this process bound it to `account`. One to another account that
    /// some other process made since then stays.
    pub fn restore(
        &self,
        session: &str,
        account: &AccountId,
        before: Option<&Binding>,
    ) -> io::Result<()> {
        let now = self.get(session);
        let (Some(target), true) = (
            self.file(session),
            now.is_some_and(|now| &now.account == account),
        ) else {
            return Ok(());
        };
        match before {
            Some(before) => self.save(session, &target, before),
            None => fs::remove_file(target),
        }
    }

    /// Waits for this CLI's other picks, then starts one. `ttl` is the census's.
    pub fn pick(&self, now: i64, ttl: i64) -> Picking<'_> {
        let lock = self
            .lock_picks()
            .inspect_err(|error| eprintln!("harness-switch: cannot lock the account pick: {error}"))
            .ok();
        Picking {
            census: self.census(now, ttl),
            sessions: self,
            _lock: lock,
        }
    }

    /// The operating system releases the lock when its holder dies, so a crashed wrapper never keeps others waiting.
    fn lock_picks(&self) -> io::Result<fs::File> {
        fs::create_dir_all(&self.dir)?;
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.dir.join(".pick.lock"))?;
        file.lock()?;
        Ok(file)
    }

    /// The account of each start that counts now, by the start's id. A start that gets its prompt meanwhile has a marker of
    /// each kind for a moment, and the new one can still be empty. So the pending ones are read first and win.
    fn recent_starts(&self, now: i64) -> BTreeMap<String, AccountId> {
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

    /// Per account: sessions started in the last [`STORM_WINDOW`], with those that have yet to get a prompt, and sessions
    /// still bound (seen within `ttl`).
    /// Also deletes bindings idle for longer than both `ttl` and the storm window, so the folder stays small; a
    /// binding another process refreshed meanwhile is kept.
    pub fn census(&self, now: i64, ttl: i64) -> BTreeMap<AccountId, Census> {
        let mut counts: BTreeMap<AccountId, Census> = BTreeMap::new();
        for account in self.recent_starts(now).into_values() {
            counts.entry(account).or_default().recent_starts += 1;
        }
        for start in self.pending(now) {
            let count = counts.entry(start.account).or_default();
            count.pending_until = count.pending_until.max(Some(start.at + PENDING_WINDOW));
        }
        let stale = |binding: &Binding| now - binding.seen_at > ttl.max(STORM_WINDOW);
        for (path, binding) in self.all() {
            if stale(&binding) {
                let again = fs::read(&path)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Binding>(&bytes).ok());
                if again.as_ref().is_none_or(stale) {
                    let _ = fs::remove_file(path);
                }
                continue;
            }
            if now - binding.seen_at < ttl {
                counts.entry(binding.account).or_default().bound += 1;
            }
        }
        counts
    }
}

/// When a marker was made and its start's id.
fn marked(marker: &Path) -> Option<(i64, String)> {
    let (at, id) = marker.file_name()?.to_str()?.split_once('-')?;
    Some((at.parse().ok()?, id.to_owned()))
}

impl Picking<'_> {
    /// Records a start on `account`, which `primes` it or not. It is pending so far.
    pub fn start(&self, store: &Store, account: &AccountId, primes: bool, now: i64) -> Start {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.subsec_nanos());
        let id = format!("{}-{nanos}.start", std::process::id());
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Census {
    pub recent_starts: u32,
    /// Until when a start there without a prompt counts.
    pub pending_until: Option<i64>,
    pub bound: u32,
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
        assert_eq!(
            sessions.get(S1),
            Some(Binding {
                account: a,
                bound_at: 10,
                seen_at: 30
            })
        );
        sessions.bind(S1, &b, 40).expect("move");
        assert_eq!(sessions.get(S1).map(|binding| binding.bound_at), Some(40));
    }

    #[test]
    fn a_restored_session_has_its_earlier_binding_unless_another_account_took_it() {
        let (_dir, sessions) = scratch("restore");
        let [a, b, c] = ["a", "b", "c"].map(AccountId::new);
        sessions.bind(S1, &a, 10).expect("bind");
        let before = sessions.get(S1);
        sessions.bind(S1, &b, 20).expect("move");
        sessions.restore(S1, &b, before.as_ref()).expect("restore");
        assert_eq!(sessions.get(S1), before);

        sessions.bind(S1, &c, 30).expect("another process");
        let taken = sessions.get(S1);
        sessions.restore(S1, &b, before.as_ref()).expect("nothing");
        assert_eq!(sessions.get(S1), taken);

        sessions.restore(S1, &c, None).expect("no binding");
        assert_eq!(sessions.get(S1), None);
        sessions.restore(S1, &c, None).expect("nothing to do");
        sessions.restore("../../escape", &c, None).expect("ignored");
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
    fn census_counts_recent_starts_and_live_bindings_and_drops_stale_ones() {
        let (_dir, sessions) = scratch("census");
        let a = AccountId::new("a");
        sessions.bind(S1, &a, 1_000).expect("bind");
        let start = |now| {
            let mut start = sessions
                .pick(now, 3_600)
                .start(&store(&sessions), &a, false, now);
            start.prompted(now);
        };
        start(1_000);
        sessions.bind(S2, &a, 1_050).expect("bind");
        start(1_050);
        let census = sessions.census(1_070, 3_600);
        assert_eq!(
            census[&a],
            Census {
                recent_starts: 1,
                pending_until: None,
                bound: 2
            }
        );
        let later = sessions.census(1_000 + 3_601, 3_600);
        assert_eq!(
            later[&a],
            Census {
                recent_starts: 0,
                pending_until: None,
                bound: 1
            }
        );
        assert_eq!(sessions.get(S1), None, "an expired binding is deleted");
        assert!(sessions.get(S2).is_some());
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
            let census = sessions.census(now, 3_600);
            census.get(&a).map_or(0, |count| count.recent_starts)
        };
        let mut start = sessions
            .pick(6_000, 3_600)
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
            .pick(6_000, 3_600)
            .start(&store(&sessions), &a, false, 6_000);
        let counted = || sessions.census(6_001, 3_600)[&a].recent_starts;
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
            .pick(6_000, 3_600)
            .start(&store(&sessions), &a, true, 6_000);
        let (path, file) = start.marker.take().expect("a marker");
        drop(file);
        assert_eq!(sessions.census(6_001, 3_600).get(&a), None);
        assert_eq!(sessions.primes(6_001).accounts, [].into());
        assert!(path.exists(), "its wrapper may be about to lock it");
        sessions.census(6_015, 3_600);
        assert!(!path.exists());
    }
}
