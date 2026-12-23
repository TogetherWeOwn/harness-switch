//! Which account each session runs on, so the next launch of the same session lands where its prompt cache is.
//!
//! One small JSON file per session in `<state>/<cli>-sessions/<session-id>.json`:
//! `{"account":"a","bound_at":1796700000,"seen_at":1796700300}`. Only session ids that are UUIDs are stored, so a
//! file name never holds anything else. Files are replaced by rename, like the usage files.
//!
//! Every launch and switch also drops a start marker in `<state>/<cli>-sessions/starts/`, holding just the account
//! id, so storm control sees a burst of starts before any of them has a session id.
//!
//! A priming pick claims its minute in `<state>/<cli>-sessions/primes/<minute>.prime`, holding the account id.
//!
//! Every pick holds `<state>/<cli>-sessions/.pick.lock` from reading the starts to writing its own, so wrappers that
//! start at once each see the others' picks.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::clock;
use crate::usage::AccountId;

pub const STORM_WINDOW: i64 = 60;

pub const PRIME_SPACING: i64 = 60;

pub const PRIME_COOLDOWN: i64 = 3600;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Binding {
    pub account: AccountId,
    /// When the session started on this account.
    pub bound_at: i64,
    /// The session's latest activity there, such as a usage reading or the end of a turn.
    pub seen_at: i64,
}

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

    fn recent_starts(&self, now: i64) -> BTreeMap<AccountId, u32> {
        let mut counts = BTreeMap::new();
        let Ok(entries) = fs::read_dir(self.dir.join("starts")) else {
            return counts;
        };
        for path in entries.filter_map(Result::ok).map(|entry| entry.path()) {
            let at = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.split('-').next())
                .and_then(|at| at.parse::<i64>().ok());
            match at {
                Some(at) if now - at < STORM_WINDOW => {
                    if let Ok(account) = fs::read_to_string(&path) {
                        *counts.entry(AccountId::new(account.trim())).or_insert(0) += 1;
                    }
                }
                _ => {
                    let _ = fs::remove_file(path);
                }
            }
        }
        counts
    }

    pub fn claim_prime(&self, account: &AccountId, now: i64) -> io::Result<bool> {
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
        let Ok(entries) = fs::read_dir(self.dir.join("primes")) else {
            return primes;
        };
        let minute = now.div_euclid(PRIME_SPACING);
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

    /// Per account: sessions started in the last [`STORM_WINDOW`], and sessions still bound (seen within `ttl`).
    /// Also deletes bindings idle for longer than both `ttl` and the storm window, so the folder stays small; a
    /// binding another process refreshed meanwhile is kept.
    pub fn census(&self, now: i64, ttl: i64) -> BTreeMap<AccountId, Census> {
        let mut counts: BTreeMap<AccountId, Census> = BTreeMap::new();
        for (account, starts) in self.recent_starts(now) {
            counts.entry(account).or_default().recent_starts = starts;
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

impl Picking<'_> {
    /// Records one session start on `account`, for storm control.
    pub fn started(&self, account: &AccountId, now: i64) -> io::Result<()> {
        let dir = self.sessions.dir.join("starts");
        fs::create_dir_all(&dir)?;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.subsec_nanos());
        fs::write(
            dir.join(format!("{now}-{}-{nanos}.start", std::process::id())),
            account.as_str(),
        )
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
    pub bound: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    const S1: &str = "0b8f6a52-3d7e-4a19-8c24-6f1e9d7b5a30";
    const S2: &str = "1c9f7b63-4e8f-4b2a-9d35-7a2f0e8c6b41";

    fn scratch(name: &str) -> Sessions {
        let dir = std::env::temp_dir().join(format!("hs-sessions-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        Sessions::new(&dir, "claude")
    }

    #[test]
    fn a_binding_keeps_its_start_on_the_same_account_and_restarts_on_another() {
        let sessions = scratch("bind");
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
    fn ids_that_are_not_uuids_are_never_stored() {
        let sessions = scratch("ids");
        sessions
            .bind("../../escape", &AccountId::new("a"), 1)
            .expect("ignored");
        assert_eq!(sessions.get("../../escape"), None);
        assert!(!sessions.dir.exists());
    }

    #[test]
    fn census_counts_recent_starts_and_live_bindings_and_drops_stale_ones() {
        let sessions = scratch("census");
        let a = AccountId::new("a");
        sessions.bind(S1, &a, 1_000).expect("bind");
        let start = |now| sessions.pick(now, 3_600).started(&a, now).expect("start");
        start(1_000);
        sessions.bind(S2, &a, 1_050).expect("bind");
        start(1_050);
        let census = sessions.census(1_070, 3_600);
        assert_eq!(
            census[&a],
            Census {
                recent_starts: 1,
                bound: 2
            }
        );
        let later = sessions.census(1_000 + 3_601, 3_600);
        assert_eq!(
            later[&a],
            Census {
                recent_starts: 0,
                bound: 1
            }
        );
        assert_eq!(sessions.get(S1), None, "an expired binding is deleted");
        assert!(sessions.get(S2).is_some());
    }

    #[test]
    fn only_one_start_per_minute_primes_and_old_claims_expire() {
        let sessions = scratch("primes");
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
}
