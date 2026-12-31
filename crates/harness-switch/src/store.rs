use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::adapter::{self, Adapter};
use crate::clock;
use crate::config::{self, Account, CliSetup};
use crate::launch;
use crate::rewrite::View;
use crate::usage::{self, AccountId, OpenWeek, Pool, Quota, Unpaid, Usage, UsageUpdate};

/// An account without a network fails every start, and must not be checked before each.
const DOUBT_AFTER: i64 = 60;

pub(crate) enum WeekSource<'a> {
    Turn(Option<OpenWeek>, UsageUpdate),
    Check(OpenWeek, &'a Usage),
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Preference {
    pub account: AccountId,
    pub expires_at: Option<i64>,
}

/// Per-account usage files plus the decision log for one CLI.
///
/// Each account has its own file, so concurrent wrappers never write the same path for different accounts.
/// Files are replaced by rename, so a reader never sees a half-written file.
#[derive(Clone)]
pub struct Store {
    cli: String,
    dir: PathBuf,
    log: PathBuf,
    /// Set in the store of a check: when it asked, in microseconds, and what was on record then.
    asked: Option<(i64, Usage)>,
}

impl Store {
    pub fn new(state_dir: &Path, cli: &str) -> Self {
        Self {
            cli: cli.to_owned(),
            dir: state_dir.join(cli),
            log: state_dir.join(format!("{cli}.log")),
            asked: None,
        }
    }

    /// The store for a check of the account that asks right after this.
    pub fn asking(&self, id: &AccountId) -> Self {
        // First, so that nothing on it is from after the question.
        let before = self.load(id);
        Self {
            asked: Some((clock::now_us(), before)),
            ..self.clone()
        }
    }

    /// The time that what comes in now is from, in microseconds. An answer is from when its check asked.
    fn as_of(&self) -> i64 {
        self.asked
            .as_ref()
            .map_or_else(clock::now_us, |(at, _)| *at)
    }

    fn observation_start(&self, fallback: i64) -> i64 {
        self.asked
            .as_ref()
            .map_or(fallback, |(at, _)| at / 1_000_000)
    }

    pub fn cli(&self) -> &str {
        &self.cli
    }

    pub fn file(&self, id: &AccountId) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn preference_file(&self) -> PathBuf {
        self.dir
            .with_file_name(format!("{}-preference.json", self.cli))
    }

    pub(crate) fn preference(&self) -> Option<Preference> {
        serde_json::from_slice(&fs::read(self.preference_file()).ok()?).ok()
    }

    pub(crate) fn prefer(&self, preference: &Preference) -> io::Result<()> {
        let path = self.preference_file();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        write_json(&path, preference)
    }

    pub(crate) fn unprefer(&self) -> io::Result<()> {
        match fs::remove_file(self.preference_file()) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    /// A missing or corrupt file reads as empty usage.
    pub fn load(&self, id: &AccountId) -> Usage {
        fs::read(self.file(id))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Usage>(&bytes).ok())
            .unwrap_or_default()
            .with_codex_lengths()
    }

    /// The limits `model` counts against, or the main ones while no model is known.
    pub fn quota(&self, model: Option<&str>) -> Quota {
        adapter::lookup(&self.cli)
            .zip(model)
            .map_or(Quota::Main, |(adapter, model)| (adapter.quota)(model))
    }

    /// Every account's usage as far as it limits the models that count against `quota`.
    pub fn load_all(&self, accounts: &[Account], quota: Quota) -> Vec<(AccountId, Usage)> {
        accounts
            .iter()
            .map(|account| (account.id.clone(), self.load(&account.id).of(quota)))
            .collect()
    }

    /// What the host may see of `setup`'s accounts together, for a line from `own`.
    pub fn view(&self, setup: &CliSetup, own: &AccountId, model: Option<&str>) -> View {
        let now = clock::now();
        let recorded: Vec<_> = setup.accounts.iter().map(|it| self.load(&it.id)).collect();
        let mut pool = Pool::default();
        for quota in Quota::ALL {
            let ids = setup.accounts.iter().map(|account| account.id.clone());
            let usages: Vec<_> = ids.zip(recorded.iter().map(|it| it.of(quota))).collect();
            let mut cands = launch::candidates(setup, &usages, &BTreeMap::new());
            cands.retain(|cand| !cand.usage.lacks_model);
            let of_quota = usage::pool(&cands, model, now);
            let windows = of_quota.windows.into_iter();
            pool.windows
                .extend(windows.map(|(name, window)| (quota.recorded_as(&name), window)));
            if quota == self.quota(model) {
                pool.all_out_until = of_quota.all_out_until;
            }
        }
        View {
            pool,
            own: self.load(own),
            alone: match &setup.accounts[..] {
                [only] => adapter::lookup(&self.cli)
                    .and_then(Adapter::default_home)
                    .is_some_and(|home| config::same_folder(&home, &only.home)),
                _ => false,
            },
            model: model.map(str::to_owned),
            now,
        }
    }

    pub fn update(&self, id: &AccountId, update: UsageUpdate, now: i64) -> io::Result<()> {
        let update = update.observed(self.observation_start(now));
        self.change_signed_in(id, now, |mut usage| {
            if self.cli == "claude" && update.blocked_until.is_none() && usage.keeps_block(now) {
                usage.update_unblocked_windows(update, now);
                return usage;
            }
            usage::apply(usage, update, now)
        })
    }

    /// Keeps the Claude and GPT models of `agy` off the account until then.
    pub fn block_3p(&self, id: &AccountId, until: i64, now: i64) -> io::Result<()> {
        self.change_signed_in(id, now, |usage| Usage {
            blocked_until_3p: Some(until),
            signed_out_at: None,
            updated_at: now,
            ..usage
        })
    }

    pub(crate) fn record_week(
        &self,
        id: &AccountId,
        started: i64,
        source: WeekSource<'_>,
    ) -> io::Result<()> {
        let lock = self.lock_file(id)?;
        match source {
            WeekSource::Check(..) => match lock.try_lock() {
                Ok(()) => {}
                Err(fs::TryLockError::WouldBlock) => return Ok(()),
                Err(fs::TryLockError::Error(e)) => return Err(e),
            },
            WeekSource::Turn(..) => lock.lock()?,
        }
        let mut usage = self.load(id);
        let now = clock::now();
        let observed_at = self.observation_start(if started > 0 { started } else { now });
        let recovered = match source {
            WeekSource::Check(week, before) => {
                if before != &usage || !usage.recover_week(week.observed(observed_at), started, now)
                {
                    return Ok(());
                }
                true
            }
            WeekSource::Turn(_, update) if !usage.keeps_block(now) => {
                let signed_out = usage.signed_out_at.is_some();
                let usage =
                    usage::apply(usage, update.observed(observed_at), now).dated(self.as_of());
                write_json(&self.file(id), &usage)?;
                if signed_out {
                    self.log(now, &format!("signed-in account={id}"));
                }
                return Ok(());
            }
            WeekSource::Turn(week, update) => {
                let current = update.windows.values().all(|w| w.resets_at > now);
                usage.update_unblocked_windows(update.observed(observed_at), now);
                current
                    && week.is_some_and(|week| {
                        usage.recover_week(week.observed(observed_at), started, now)
                    })
            }
        };
        write_json(&self.file(id), &usage.dated(self.as_of()))?;
        drop(lock);
        if recovered {
            self.log(now, &format!("weekly-reset account={id}"));
        }
        Ok(())
    }

    /// Records what shows a sign-in. That takes the mark off a signed-out account, which the log tells.
    fn change_signed_in(
        &self,
        id: &AccountId,
        now: i64,
        edit: impl FnOnce(Usage) -> Usage,
    ) -> io::Result<()> {
        if self.tell(id, |usage| edit(usage).dated(self.as_of()))? {
            self.log(now, &format!("signed-in account={id}"));
        }
        Ok(())
    }

    pub fn replace(
        &self,
        id: &AccountId,
        full: UsageUpdate,
        confirmed_usable: bool,
        now: i64,
    ) -> io::Result<()> {
        let full = full.observed(self.observation_start(now));
        self.change_signed_in(id, now, |usage| {
            usage::replace(usage, full, confirmed_usable, now)
        })
    }

    /// Makes the next start check the account's usage, as after a sign-in, which may have put another account behind
    /// the home. The old windows and any limit hold until that check.
    pub fn expire(&self, id: &AccountId) -> io::Result<()> {
        self.change(id, |usage| Usage {
            models: usage.models.expired(),
            unsure_since: Some(self.as_of()),
            updated_at: 0,
            ..usage
        })
    }

    /// As [`Self::expire`], at most once in [`DOUBT_AFTER`] seconds. Only an earlier doubt counts, because a sign-in can be
    /// lost right after a reading. A signed-out account is not in doubt, unless a check that asked before brings it back.
    pub fn doubt(&self, id: &AccountId, now: i64) -> io::Result<()> {
        self.tell(id, |usage| {
            if usage.doubted_at.is_some_and(|at| now - at < DOUBT_AFTER) {
                return usage;
            }
            let unsure = Usage {
                unsure_since: Some(self.as_of()),
                ..usage
            };
            if unsure.signed_out_at.is_some() {
                return unsure;
            }
            Usage {
                doubted_at: Some(now),
                updated_at: 0,
                ..unsure
            }
        })?;
        Ok(())
    }

    /// Notes that a check of the account told nothing new, so the next one waits as after a reading.
    pub fn checked(&self, id: &AccountId, now: i64) -> io::Result<()> {
        self.tell(id, |usage| Usage {
            updated_at: now,
            ..usage
        })?;
        Ok(())
    }

    /// Returns whether the account counted as signed in before.
    pub fn sign_out(&self, id: &AccountId, now: i64) -> io::Result<bool> {
        let mut was_signed_in = false;
        self.tell(id, |usage| {
            was_signed_in = usage.signed_out_at.is_none();
            Usage {
                signed_out_at: usage.signed_out_at.or(Some(now)),
                as_of: Some(self.as_of()),
                updated_at: now,
                ..usage
            }
        })?;
        Ok(was_signed_in)
    }

    /// As [`Self::expire`], for an account that is signed in for all anyone knows.
    pub fn sign_in(&self, id: &AccountId, now: i64) -> io::Result<()> {
        self.change_signed_in(id, now, |usage| usage.signed_in(now))
    }

    /// As [`Self::sign_in`], but an account that counted as signed in keeps its reading and the time of it, which an early
    /// end of a Claude week needs.
    pub fn confirm_sign_in(&self, id: &AccountId, now: i64) -> io::Result<()> {
        self.change_signed_in(id, now, |usage| {
            if usage.signed_out_at.is_some() || usage.never_signed_in() {
                usage.signed_in(now)
            } else {
                usage
            }
        })
    }

    /// Records the models the account's CLI listed. None of them means that it was asked and could not tell.
    pub fn record_models(
        &self,
        id: &AccountId,
        listed: BTreeMap<String, String>,
        now: i64,
    ) -> io::Result<()> {
        self.record_catalog(id, listed, Vec::new(), now)
    }

    pub(crate) fn record_catalog(
        &self,
        id: &AccountId,
        listed: BTreeMap<String, String>,
        rows: Vec<serde_json::Value>,
        now: i64,
    ) -> io::Result<()> {
        self.change(id, |mut usage| {
            usage.models = usage.models.replaced(listed, now);
            if !rows.is_empty() {
                usage.models.codex_rows = rows;
            }
            usage
        })
    }

    /// Makes the next start list the account's models.
    pub fn list_again(&self, id: &AccountId) -> io::Result<()> {
        self.change(id, |mut usage| {
            usage.models.ask_again_at = 0;
            usage
        })
    }

    /// Records that the account refused `model`.
    pub fn refuse_model(&self, id: &AccountId, model: &str, at: i64) -> io::Result<()> {
        self.change(id, |usage| Usage {
            models: usage.models.refused(model, at),
            ..usage
        })
    }

    /// Records that the account served `model`.
    pub fn serve_model(&self, id: &AccountId, model: &str) -> io::Result<()> {
        self.change(id, |usage| Usage {
            models: usage.models.served(model),
            ..usage
        })
    }

    /// Keeps starts off an account that is not paid for, and returns until when.
    pub fn unpaid(&self, id: &AccountId, now: i64) -> io::Result<i64> {
        let mut until = now;
        self.change(id, |usage| {
            let unpaid = Unpaid::again(usage.unpaid, now);
            until = unpaid.until;
            let usage = Usage {
                blocked_until: Some(until),
                weekly_blocked_at: None,
                unpaid: Some(unpaid),
                updated_at: now,
                ..usage
            };
            usage.dated(self.as_of())
        })?;
        Ok(until)
    }

    /// Notes a prompt for the account. Once the wait of an unpaid one is over, that prompt tests it, and other starts stay
    /// away for [`usage::TEST_SECONDS`] unless it can tell sooner.
    pub fn test_unpaid(&self, id: &AccountId, now: i64) -> io::Result<()> {
        let due = |usage: &Usage| usage.unpaid.is_some_and(|unpaid| unpaid.until <= now);
        if !due(&self.load(id)) {
            return Ok(());
        }
        self.change(id, |usage| match due(&usage) {
            true => Usage {
                blocked_until: Some(now + usage::TEST_SECONDS),
                ..usage
            },
            false => usage,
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
                models: usage.models.expired(),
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
                models: usage.models.expired(),
                ..usage
            }
        })?;
        Ok(was)
    }

    /// Records what a check, a session or a login tells, in whatever order that comes in, and returns whether that brings a
    /// signed-out account back. An answer gives way to all that is from after its question. When only a later check can settle
    /// what happened since, an answer counts for nothing but a sign-out, and that check stays due.
    fn tell(&self, id: &AccountId, edit: impl FnOnce(Usage) -> Usage) -> io::Result<bool> {
        let mut is_back = false;
        self.change(id, |usage| {
            let is_later = |time: fn(&Usage) -> Option<i64>| {
                self.asked.as_ref().is_some_and(|(at, before)| {
                    // What was on record then is older, whatever a clock that was set back since makes of it.
                    time(&usage) > Some(*at) && time(&usage) != time(before)
                })
            };
            if is_later(|usage| usage.as_of) {
                return usage;
            }
            let is_outdated = is_later(|usage| usage.unsure_since);
            let was_out = usage.signed_out_at.is_some();
            let told = edit(usage.clone());
            let is_out = told.signed_out_at.is_some();
            if !is_outdated {
                is_back = was_out && !is_out;
                return told;
            }
            if was_out || !is_out {
                return usage;
            }
            Usage {
                unsure_since: usage.unsure_since,
                updated_at: 0,
                ..told
            }
        })?;
        Ok(is_back)
    }

    /// Wrappers on one account change its file at once, so the read, edit and write hold that account's lock.
    /// The lock lives in its own file because the rename replaces the usage file.
    fn change(&self, id: &AccountId, edit: impl FnOnce(Usage) -> Usage) -> io::Result<()> {
        let lock = self.lock_file(id)?;
        lock.lock()?;
        write_json(&self.file(id), &edit(self.load(id)))
    }

    fn lock_file(&self, id: &AccountId) -> io::Result<fs::File> {
        fs::create_dir_all(&self.dir)?;
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.dir.join(format!(".{id}.lock")))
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

fn write_json(target: &Path, value: &impl serde::Serialize) -> io::Result<()> {
    let temp = target.with_extension(format!("{}.tmp", std::process::id()));
    let bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
    fs::write(&temp, bytes)?;
    fs::rename(&temp, target).inspect_err(|_| {
        let _ = fs::remove_file(&temp);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch::Scratch;
    use crate::usage::{Models, Window};

    #[test]
    fn unknown_and_corrupt_accounts_read_as_empty_usage() {
        let dir = Scratch::new("store-corrupt");
        let store = Store::new(&dir, "claude");
        let id = AccountId::new("a");
        assert_eq!(store.load(&id), Usage::default());
        fs::create_dir_all(dir.join("claude")).expect("mkdir");
        fs::write(store.file(&id), b"{not json").expect("write");
        assert_eq!(store.load(&id), Usage::default());
    }

    #[test]
    fn updates_accumulate_per_account_and_leave_no_temp_files() {
        let dir = Scratch::new("store-update");
        let store = Store::new(&dir, "claude");
        let (a, b) = (AccountId::new("a"), AccountId::new("b"));
        let five_hour = |used| UsageUpdate {
            windows: [("five_hour".to_owned(), Window::new(used, 99))].into(),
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
        let dir = Scratch::new("store-expire");
        let store = Store::new(&dir, "antigravity");
        let id = AccountId::new("a");
        let limit = UsageUpdate {
            windows: [("five_hour".to_owned(), Window::new(0.5, 99))].into(),
            blocked_until: Some(99),
        };
        std::thread::scope(|scope| {
            scope.spawn(|| (0..50).for_each(|_| store.expire(&id).expect("expire")));
            scope.spawn(|| store.update(&id, limit.clone(), 10).expect("limit"));
            scope.spawn(|| store.disable(&id, 10).expect("provider"));
            scope.spawn(|| store.set_disabled_by_user(&id, true).expect("user"));
        });
        store.expire(&id).expect("expire");
        let after = store.load(&id);
        assert_eq!(
            after,
            Usage {
                windows: [(
                    "five_hour".to_owned(),
                    Window {
                        observed_at: Some(10),
                        ..Window::new(0.5, 99)
                    },
                )]
                .into(),
                blocked_until: limit.blocked_until,
                blocked_until_3p: None,
                weekly_blocked_at: None,
                disabled_at: Some(10),
                signed_out_at: None,
                doubted_at: None,
                signed_in_at: None,
                as_of: after.as_of,
                unsure_since: after.unsure_since,
                unpaid: None,
                models: Models::default(),
                updated_at: 0,
                disabled_by_user: true,
                lacks_model: false,
            }
        );
    }

    #[test]
    fn a_repeated_weekly_limit_wins_over_a_turn_that_started_before_it() {
        let dir = Scratch::new("store-new-weekly-limit");
        let store = Store::new(&dir, "claude");
        let id = AccountId::new("a");
        let started = clock::now() - 10;
        let until = started + 86400;
        let limit = UsageUpdate {
            windows: [("seven_day".into(), Window::new(1.0, until))].into(),
            blocked_until: Some(until),
        };
        let short = UsageUpdate {
            windows: [("five_hour".into(), Window::new(0.1, started + 3600))].into(),
            blocked_until: None,
        };
        store
            .update(&id, limit.clone(), started - 10)
            .expect("limit");
        store.update(&id, short.clone(), started).expect("usage");
        store.update(&id, limit, started + 1).expect("new limit");
        store.update(&id, short, started + 2).expect("usage");
        let reset = until + 86400;
        let reading = UsageUpdate {
            windows: [("seven_day".into(), Window::new(0.31, reset))].into(),
            blocked_until: None,
        };
        store
            .record_week(
                &id,
                started,
                WeekSource::Turn(OpenWeek::new(0.31, reset), reading),
            )
            .expect("reading");
        let after = store.load(&id);
        assert_eq!(after.blocked_until, Some(until));
        assert_eq!(
            after.windows["seven_day"],
            Window {
                observed_at: Some(started + 1),
                ..Window::new(1.0, until)
            }
        );
        assert_eq!(after.windows["five_hour"].observed_at, Some(started + 2));
    }

    #[test]
    fn a_full_check_dates_both_quotas_from_its_start_even_after_a_block() {
        let dir = Scratch::new("store-check-windows");
        let store = Store::new(&dir, "antigravity");
        let id = AccountId::new("a");
        let check = Store {
            asked: Some((20_900_000, store.load(&id))),
            ..store.clone()
        };
        let full = UsageUpdate {
            windows: [
                ("five_hour".into(), Window::new(0.3, 500)),
                ("five_hour_3p".into(), Window::new(0.4, 600)),
            ]
            .into(),
            blocked_until: None,
        };
        check.replace(&id, full, true, 30).expect("full reading");
        store
            .block_3p(&id, 600, 40)
            .expect("block without a reading");
        let cache: serde_json::Value =
            serde_json::from_slice(&fs::read(store.file(&id)).expect("usage file"))
                .expect("usage JSON");
        assert_eq!(cache["updated_at"], 40);
        assert_eq!(cache["blocked_until_3p"], 600);
        assert_eq!(cache["windows"]["five_hour"]["observed_at"], 20);
        assert_eq!(cache["windows"]["five_hour_3p"]["observed_at"], 20);
    }

    #[test]
    fn concurrent_updates_to_one_account_keep_every_window() {
        let dir = Scratch::new("store-concurrent");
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
                                        Window::new(f64::from(round) / 20.0, 99),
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
        let dir = Scratch::new("store-log");
        let store = Store::new(&dir, "claude");
        store.log(0, "pick account=a headroom=1.00");
        store.log(0, "no-account-left");
        let text = fs::read_to_string(dir.join("claude.log")).expect("log");
        assert_eq!(
            text,
            "1970-01-01T00:00:00Z pick account=a headroom=1.00\n1970-01-01T00:00:00Z no-account-left\n"
        );
    }

    #[test]
    fn a_signed_out_account_keeps_its_first_time_until_a_reading_or_a_sign_in() {
        let dir = Scratch::new("store-signed-out");
        let (store, a) = (Store::new(&dir, "claude"), AccountId::new("a"));
        let since = || store.load(&a).signed_out_at;
        assert!(store.sign_out(&a, 10).expect("sign out"));
        assert!(!store.sign_out(&a, 20).expect("again"));
        store.checked(&a, 30).expect("check");
        assert_eq!((since(), store.load(&a).updated_at), (Some(10), 30));
        store
            .update(&a, UsageUpdate::default(), 40)
            .expect("reading");
        assert_eq!(since(), None);
        store.sign_out(&a, 50).expect("sign out");
        store.sign_in(&a, 60).expect("sign in");
        assert_eq!((since(), store.load(&a).updated_at), (None, 0));
        let log = fs::read_to_string(dir.join("claude.log")).expect("log");
        assert_eq!(log.matches("signed-in account=a").count(), 2, "{log}");
    }

    #[test]
    fn a_doubt_leads_to_one_check_a_minute_whatever_the_check_says() {
        let dir = Scratch::new("store-doubt");
        let (store, a) = (Store::new(&dir, "antigravity"), AccountId::new("a"));
        let doubt = |now| {
            store.doubt(&a, now).expect("doubt");
            store.load(&a).updated_at
        };
        let read = |now| store.update(&a, UsageUpdate::default(), now).expect("read");
        read(100);
        assert_eq!(doubt(105), 0);
        read(106);
        assert_eq!(doubt(164), 106);
        store.checked(&a, 164).expect("check");
        assert_eq!(doubt(165), 0);

        store.sign_out(&a, 166).expect("sign out");
        assert_eq!(doubt(1_000), 166);
    }

    /// A session that still runs an older version leaves the times out, and after a clock was set back they can lie ahead
    /// until it catches up.
    #[test]
    fn the_newer_check_wins_whatever_times_were_on_record_when_it_asked() {
        for ahead in [None, Some(20_000)] {
            let dir = Scratch::new("store-times");
            let (store, a) = (Store::new(&dir, "codex"), AccountId::new("a"));
            store.checked(&a, 5).expect("a record");
            let time = ahead.map(|ahead| clock::now_us() + ahead);
            let recorded = Usage {
                as_of: time,
                unsure_since: time,
                ..store.load(&a)
            };
            write_json(&store.file(&a), &recorded).expect("times");
            let (older, newer) = (store.asking(&a), store.asking(&a));
            std::thread::sleep(std::time::Duration::from_micros(20_000));
            assert!(newer.sign_out(&a, 10).expect("newer answer"), "{ahead:?}");
            older
                .update(&a, UsageUpdate::default(), 20)
                .expect("older answer");
            let after = store.load(&a);
            assert_eq!((after.signed_out_at, after.updated_at), (Some(10), 10));
        }
    }

    #[test]
    fn a_weekly_check_lifts_a_block_from_before_a_repeated_login_and_counts_from_when_it_asked() {
        let dir = Scratch::new("store-weekly-check");
        let (store, a) = (Store::new(&dir, "claude"), AccountId::new("a"));
        let now = clock::now();
        let until = now + 86_400;
        let limit = UsageUpdate {
            windows: [("seven_day".into(), Window::new(1.0, until))].into(),
            blocked_until: Some(until),
        };
        store.update(&a, limit, now - 60).expect("limit");
        store.confirm_sign_in(&a, now).expect("repeated login");

        let before = store.load(&a);
        let [older, weekly, newer] = [(); 3].map(|()| store.asking(&a));
        let week = OpenWeek::new(0.2, until + 86_400).expect("a week with room");
        // It does not wait for the lock, which a process that another test starts can hold for a moment.
        let is_lifted = (0..1000).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(1));
            weekly
                .record_week(&a, now, WeekSource::Check(week, &before))
                .expect("weekly check");
            store.load(&a).blocked_until.is_none()
        });
        assert!(is_lifted);
        assert_eq!(
            store.load(&a).windows["seven_day"].observed_at,
            Some(weekly.observation_start(now))
        );
        assert!(!older.sign_out(&a, now).expect("older answer"));
        assert_eq!(store.load(&a).signed_out_at, None);
        assert!(newer.sign_out(&a, now).expect("newer answer"));
    }

    #[test]
    fn an_unpaid_account_waits_until_a_turn_reports_usage() {
        let dir = Scratch::new("store-unpaid");
        let (store, a) = (Store::new(&dir, "claude"), AccountId::new("a"));
        let reading = || UsageUpdate {
            windows: [("five_hour".to_owned(), Window::new(0.5, 9_999))].into(),
            blocked_until: None,
        };
        let until = store.unpaid(&a, 100).expect("unpaid");
        assert_eq!(store.unpaid(&a, 160).expect("same wait"), until);
        assert!(store.load(&a).unpaid.is_some());

        store.test_unpaid(&a, until - 1).expect("during the wait");
        assert_eq!(store.load(&a).blocked_until, Some(until));
        store.test_unpaid(&a, until).expect("after it");
        let test_ends = until + crate::usage::TEST_SECONDS;
        assert_eq!(store.load(&a).blocked_until, Some(test_ends));

        store.update(&a, reading(), until + 1).expect("turn");
        let usage = store.load(&a);
        assert_eq!((usage.unpaid, usage.blocked_until), (None, None));
    }
}
