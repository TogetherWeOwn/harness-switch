//! Which account each session runs on, so the next launch of the same session lands where its prompt cache is.
//!
//! One small JSON file per session in `<state>/<cli>-sessions/<session-id>.json`:
//! `{"account":"a","bound_at":1796700000,"seen_at":1796700300}`. Only session ids that are UUIDs are stored, so a
//! file name never holds anything else. Files are replaced by rename, like the usage files.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::usage::AccountId;

/// The window a session start counts toward storm control.
pub const STORM_WINDOW: i64 = 60;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Binding {
    pub account: AccountId,
    /// When the session last started on this account. Storm control counts these.
    pub bound_at: i64,
    /// The session's latest activity: a launch, a usage reading or the end of a turn.
    pub seen_at: i64,
}

pub struct Sessions {
    dir: PathBuf,
}

/// Claude and Codex session ids are UUIDs. Anything else is never used as a file name.
pub fn is_session_id(value: &str) -> bool {
    value.len() == 36
        && value.char_indices().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        })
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

    /// Marks the session active now, on whatever account it is bound to.
    pub fn touch(&self, session: &str, now: i64) -> io::Result<()> {
        match (self.file(session), self.get(session)) {
            (Some(target), Some(binding)) if binding.seen_at < now => self.save(
                session,
                &target,
                &Binding {
                    seen_at: now,
                    ..binding
                },
            ),
            _ => Ok(()),
        }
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
    /// Also deletes bindings idle for longer than both `ttl` and the storm window, so the folder stays small.
    pub fn census(&self, now: i64, ttl: i64) -> BTreeMap<AccountId, Census> {
        let mut counts: BTreeMap<AccountId, Census> = BTreeMap::new();
        for (path, binding) in self.all() {
            let idle = now - binding.seen_at;
            if idle > ttl.max(STORM_WINDOW) {
                let _ = fs::remove_file(path);
                continue;
            }
            let count = counts.entry(binding.account).or_default();
            if now - binding.bound_at < STORM_WINDOW {
                count.recent_starts += 1;
            }
            if idle <= ttl {
                count.bound += 1;
            }
        }
        counts
    }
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
        sessions.touch(S1, 30).expect("touch");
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
        sessions.bind(S2, &a, 1_050).expect("bind");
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
}
