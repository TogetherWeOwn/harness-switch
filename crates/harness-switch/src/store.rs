use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::clock;
use crate::config::Account;
use crate::rewrite::View;
use crate::usage::{self, AccountId, Usage, UsageUpdate};

/// Per-account usage files plus the decision log for one CLI.
///
/// Each account has its own file, so concurrent wrappers never write the same path for different accounts.
/// Files are replaced by rename, so a reader never sees a half-written file.
pub struct Store {
    cli: String,
    dir: PathBuf,
    log: PathBuf,
}

impl Store {
    pub fn new(state_dir: &Path, cli: &str) -> Self {
        Self {
            cli: cli.to_owned(),
            dir: state_dir.join(cli),
            log: state_dir.join(format!("{cli}.log")),
        }
    }

    pub fn cli(&self) -> &str {
        &self.cli
    }

    pub fn file(&self, id: &AccountId) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    /// A missing or corrupt file reads as empty usage.
    pub fn load(&self, id: &AccountId) -> Usage {
        fs::read(self.file(id))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn load_all(&self, accounts: &[Account]) -> Vec<(AccountId, Usage)> {
        accounts
            .iter()
            .map(|account| (account.id.clone(), self.load(&account.id)))
            .collect()
    }

    /// What the host may see of `accounts` together, for a line from `own`. The pool holds the accounts new work can
    /// go to, so a cordoned, ended or disabled account neither adds usage nor keeps the pool from being out.
    pub fn view(&self, accounts: &[Account], own: &AccountId, model: Option<&str>) -> View {
        let now = clock::now();
        let open: Vec<_> = accounts
            .iter()
            .filter(|account| !account.cordon && account.ends_at.is_none_or(|end| end > now))
            .map(|account| (account.id.clone(), self.load(&account.id)))
            .collect();
        View {
            pool: usage::pool(&open, model, now),
            own: self.load(own),
            now,
        }
    }

    pub fn update(&self, id: &AccountId, update: UsageUpdate, now: i64) -> io::Result<()> {
        self.change(id, |usage| usage::apply(usage, update, now))
    }

    /// Makes the next start check the account's usage, as after a sign-in, which may have put another account behind
    /// the home. The old windows and any limit hold until that check.
    pub fn expire(&self, id: &AccountId) -> io::Result<()> {
        self.change(id, |usage| Usage {
            updated_at: 0,
            ..usage
        })
    }

    pub fn disable(&self, id: &AccountId, now: i64) -> io::Result<()> {
        self.change(id, |usage| Usage {
            disabled_at: usage.disabled_at.or(Some(now)),
            ..usage
        })
    }

    /// Returns whether the account was disabled.
    pub fn restore(&self, id: &AccountId) -> io::Result<bool> {
        let mut was_disabled = false;
        self.change(id, |usage| {
            was_disabled = usage.disabled_at.is_some();
            Usage {
                disabled_at: None,
                ..usage
            }
        })?;
        Ok(was_disabled)
    }

    /// Takes the account out of rotation (`true`) or back in, keeping its usage and any limit. Returns whether it was
    /// disabled before, so a repeat is a no-op the caller can name.
    pub fn set_disabled_by_user(&self, id: &AccountId, disabled: bool) -> io::Result<bool> {
        let mut was = false;
        self.change(id, |usage| {
            was = usage.disabled_by_user;
            Usage {
                disabled_by_user: disabled,
                ..usage
            }
        })?;
        Ok(was)
    }

    /// Wrappers on one account change its file at once, so the read, edit and write hold that account's lock.
    /// The lock lives in its own file because the rename replaces the usage file.
    fn change(&self, id: &AccountId, edit: impl FnOnce(Usage) -> Usage) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.dir.join(format!(".{id}.lock")))?;
        lock.lock()?;
        self.save(id, &edit(self.load(id)))
    }

    fn save(&self, id: &AccountId, usage: &Usage) -> io::Result<()> {
        let target = self.file(id);
        let temp = self.dir.join(format!(".{id}.{}.tmp", std::process::id()));
        let bytes = serde_json::to_vec(usage).map_err(io::Error::other)?;
        fs::write(&temp, bytes)?;
        fs::rename(&temp, &target).inspect_err(|_| {
            let _ = fs::remove_file(&temp);
        })
    }

    /// Decisions only: never stream content.
    pub fn log(&self, now: i64, message: &str) {
        let line = format!("{} {message}\n", clock::rfc3339(now));
        let written = self
            .log
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| OpenOptions::new().create(true).append(true).open(&self.log))
            .and_then(|mut file| file.write_all(line.as_bytes()));
        if let Err(error) = written {
            eprintln!(
                "harness-switch: cannot write {}: {error}",
                self.log.display()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::Window;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hs-store-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn unknown_and_corrupt_accounts_read_as_empty_usage() {
        let dir = scratch("corrupt");
        let store = Store::new(&dir, "claude");
        let id = AccountId::new("a");
        assert_eq!(store.load(&id), Usage::default());
        fs::create_dir_all(dir.join("claude")).expect("mkdir");
        fs::write(store.file(&id), b"{not json").expect("write");
        assert_eq!(store.load(&id), Usage::default());
    }

    #[test]
    fn updates_accumulate_per_account_and_leave_no_temp_files() {
        let dir = scratch("update");
        let store = Store::new(&dir, "claude");
        let (a, b) = (AccountId::new("a"), AccountId::new("b"));
        let five_hour = |used| UsageUpdate {
            windows: [(
                "five_hour".to_owned(),
                Window {
                    used,
                    resets_at: 99,
                },
            )]
            .into(),
            blocked_until: None,
        };
        store.update(&a, five_hour(0.1), 10).expect("update");
        store.update(&a, five_hour(0.6), 20).expect("update");
        assert_eq!(store.load(&a).windows["five_hour"].used, 0.6);
        assert_eq!(store.load(&a).updated_at, 20);
        assert_eq!(store.load(&b), Usage::default());
        let mut names: Vec<_> = fs::read_dir(dir.join("claude"))
            .expect("dir")
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .collect();
        names.sort();
        assert_eq!(names, [".a.lock", "a.json"]);
    }

    #[test]
    fn expiring_a_reading_amid_other_writers_loses_no_flag_limit_or_window() {
        let dir = scratch("expire");
        let store = Store::new(&dir, "antigravity");
        let id = AccountId::new("a");
        let limit = UsageUpdate {
            windows: [(
                "five_hour".to_owned(),
                Window {
                    used: 0.5,
                    resets_at: 99,
                },
            )]
            .into(),
            blocked_until: Some(99),
        };
        std::thread::scope(|scope| {
            scope.spawn(|| (0..50).for_each(|_| store.expire(&id).expect("expire")));
            scope.spawn(|| store.update(&id, limit.clone(), 10).expect("limit"));
            scope.spawn(|| store.disable(&id, 10).expect("provider"));
            scope.spawn(|| store.set_disabled_by_user(&id, true).expect("user"));
        });
        store.expire(&id).expect("expire");
        assert_eq!(
            store.load(&id),
            Usage {
                windows: limit.windows,
                blocked_until: limit.blocked_until,
                disabled_at: Some(10),
                updated_at: 0,
                disabled_by_user: true,
            }
        );
    }

    #[test]
    fn concurrent_updates_to_one_account_keep_every_window() {
        let dir = scratch("concurrent");
        let store = Store::new(&dir, "claude");
        let id = AccountId::new("a");
        let writers = 8;
        let failed = std::thread::scope(|scope| {
            let runs: Vec<_> = (0..writers)
                .map(|writer| {
                    let (store, id) = (&store, &id);
                    scope.spawn(move || {
                        (0..20)
                            .filter(|&round| {
                                let update = UsageUpdate {
                                    windows: [(
                                        format!("w{writer}"),
                                        Window {
                                            used: f64::from(round) / 20.0,
                                            resets_at: 99,
                                        },
                                    )]
                                    .into(),
                                    blocked_until: None,
                                };
                                store.update(id, update, 10).is_err()
                            })
                            .count()
                    })
                })
                .collect();
            runs.into_iter()
                .map(|run| run.join().expect("writer"))
                .sum::<usize>()
        });
        let windows = store.load(&id).windows;
        let kept: Vec<_> = windows.keys().cloned().collect();
        let all: Vec<_> = (0..writers).map(|writer| format!("w{writer}")).collect();
        assert_eq!(kept, all);
        assert!(windows.values().all(|window| window.used == 0.95));
        assert_eq!(failed, 0);
    }

    #[test]
    fn log_appends_one_timestamped_line_per_decision() {
        let dir = scratch("log");
        let store = Store::new(&dir, "claude");
        store.log(0, "pick account=a headroom=1.00");
        store.log(0, "no-account-left");
        let text = fs::read_to_string(dir.join("claude.log")).expect("log");
        assert_eq!(
            text,
            "1970-01-01T00:00:00Z pick account=a headroom=1.00\n1970-01-01T00:00:00Z no-account-left\n"
        );
    }
}
