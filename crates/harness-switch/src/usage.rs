//! Usage domain and the on-disk state-file format. Pure: no I/O.
//!
//! One JSON file per account holds a serialized [`Usage`]:
//! `{"windows":{"five_hour":{"used":0.4,"resets_at":1796706000}},"blocked_until":null,"updated_at":1796700000}`.
//! `used` is 0..=1, every time is unix seconds. Missing fields read as empty. An account its provider disabled also has
//! `"disabled_at":<when it was seen>`, which only `harness-switch account restore` clears. An account the user took out
//! of rotation has `"disabled_by_user":true`, which only `harness-switch account enable` clears. No reading or reset
//! clears either.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct AccountId(String);

impl AccountId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for AccountId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Window {
    pub used: f64,
    pub resets_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Usage {
    pub windows: BTreeMap<String, Window>,
    pub blocked_until: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled_at: Option<i64>,
    pub updated_at: i64,
    /// Set by `account disable`, cleared only by `account enable`. No session starts or resumes here meanwhile.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub disabled_by_user: bool,
}

impl Usage {
    /// Disabled by its provider or by the user: nothing starts or resumes here, and it is no part of the pool.
    pub fn disabled(&self) -> bool {
        self.disabled_at.is_some() || self.disabled_by_user
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageUpdate {
    pub windows: BTreeMap<String, Window>,
    pub blocked_until: Option<i64>,
}

pub fn apply(usage: Usage, update: UsageUpdate, now: i64) -> Usage {
    let mut windows = usage.windows;
    windows.extend(update.windows);
    let blocked_until = update
        .blocked_until
        .or_else(|| usage.blocked_until.filter(|&until| until > now));
    Usage {
        windows,
        blocked_until,
        updated_at: now,
        ..usage
    }
}

const UNKNOWN_RESET_WAIT: i64 = 3600;

/// When a limit lifts: the reset time the CLI reported, else the latest reset among windows that are full,
/// else a short wait, so a limit never blocks an account for ever.
pub fn block_end(windows: &BTreeMap<String, Window>, reported: Option<i64>, now: i64) -> i64 {
    reported
        .or_else(|| {
            windows
                .values()
                .filter(|window| window.used >= 1.0 && window.resets_at > now)
                .map(|window| window.resets_at)
                .max()
        })
        .unwrap_or(now + UNKNOWN_RESET_WAIT)
}

/// Every account of one CLI that work can still go to, taken together.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Pool {
    /// Per window: the mean use over the accounts that report it, and its soonest reset still ahead.
    pub windows: BTreeMap<String, Window>,
    /// When every account is blocked: when the first one unblocks.
    pub all_out_until: Option<i64>,
}

pub fn pool(accounts: &[(AccountId, Usage)], now: i64) -> Pool {
    let accounts: Vec<_> = accounts
        .iter()
        .filter(|(_, usage)| !usage.disabled())
        .collect();
    let mut seen = BTreeMap::<&str, Vec<Window>>::new();
    for (_, usage) in &accounts {
        for (name, window) in &usage.windows {
            seen.entry(name).or_default().push(*window);
        }
    }
    let windows = seen
        .into_iter()
        .filter_map(|(name, windows)| {
            let ahead: Vec<_> = windows.iter().filter(|w| w.resets_at > now).collect();
            let used = ahead.iter().map(|w| w.used).sum::<f64>() / windows.len() as f64;
            let soonest = |used_only: bool| {
                ahead
                    .iter()
                    .filter(|w| !used_only || w.used > 0.0)
                    .map(|w| w.resets_at)
                    .min()
            };
            let resets_at = soonest(true).or_else(|| soonest(false))?;
            Some((name.to_owned(), Window { used, resets_at }))
        })
        .collect();
    let all_out_until = accounts
        .iter()
        .map(|(_, usage)| usage.blocked_until.filter(|&until| until > now))
        .collect::<Option<Vec<_>>>()
        .and_then(|until| until.into_iter().min());
    Pool {
        windows,
        all_out_until,
    }
}

/// When every account is blocked: the one that unblocks first, so the user sees the real limit message. A disabled
/// account never unblocks.
pub fn soonest_unblocked(accounts: &[(AccountId, Usage)]) -> Option<AccountId> {
    let mut best: Option<(&AccountId, i64)> = None;
    for (id, usage) in accounts.iter().filter(|(_, usage)| !usage.disabled()) {
        let until = usage.blocked_until.unwrap_or(i64::MIN);
        if best.is_none_or(|(_, best_until)| until < best_until) {
            best = Some((id, until));
        }
    }
    best.map(|(id, _)| id.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_000_000;

    fn id(name: &str) -> AccountId {
        AccountId::new(name)
    }

    fn window(used: f64, resets_at: i64) -> Window {
        Window { used, resets_at }
    }

    fn usage_with(windows: &[(&str, Window)], blocked_until: Option<i64>) -> Usage {
        Usage {
            windows: windows
                .iter()
                .map(|(name, w)| ((*name).to_owned(), *w))
                .collect(),
            blocked_until,
            ..Usage::default()
        }
    }

    #[test]
    fn apply_merges_windows_and_keeps_untouched_ones() {
        let before = usage_with(
            &[
                ("five_hour", window(0.1, NOW + 10)),
                ("seven_day", window(0.5, NOW + 10)),
            ],
            None,
        );
        let update = UsageUpdate {
            windows: [("five_hour".to_owned(), window(0.3, NOW + 20))].into(),
            blocked_until: None,
        };
        let after = apply(before, update, NOW);
        assert_eq!(after.windows["five_hour"], window(0.3, NOW + 20));
        assert_eq!(after.windows["seven_day"], window(0.5, NOW + 10));
        assert_eq!(after.updated_at, NOW);
    }

    #[test]
    fn apply_rejected_update_blocks_the_account() {
        let update = UsageUpdate {
            windows: BTreeMap::new(),
            blocked_until: Some(NOW + 500),
        };
        let after = apply(Usage::default(), update, NOW);
        assert_eq!(after.blocked_until, Some(NOW + 500));
    }

    #[test]
    fn apply_plain_update_keeps_a_live_block_and_drops_an_expired_one() {
        let plain = || UsageUpdate::default();
        let live = apply(usage_with(&[], Some(NOW + 5)), plain(), NOW);
        assert_eq!(live.blocked_until, Some(NOW + 5));
        let expired = apply(usage_with(&[], Some(NOW - 5)), plain(), NOW);
        assert_eq!(expired.blocked_until, None);
    }

    fn accounts(entries: &[(&str, Usage)]) -> Vec<(AccountId, Usage)> {
        entries
            .iter()
            .map(|(name, usage)| (id(name), usage.clone()))
            .collect()
    }

    #[test]
    fn soonest_unblocked_prefers_the_earliest_block_end() {
        let all = accounts(&[
            ("a", usage_with(&[], Some(NOW + 900))),
            ("b", usage_with(&[], Some(NOW + 100))),
        ]);
        assert_eq!(soonest_unblocked(&all), Some(id("b")));
    }

    #[test]
    fn pool_averages_each_window_over_the_accounts_that_report_it() {
        let all = accounts(&[
            (
                "a",
                usage_with(
                    &[
                        ("five_hour", window(0.8, NOW + 300)),
                        ("seven_day", window(0.6, NOW + 9_000)),
                    ],
                    None,
                ),
            ),
            (
                "b",
                usage_with(
                    &[
                        ("five_hour", window(0.0, NOW + 100)),
                        ("seven_day", window(0.9, NOW - 5)),
                    ],
                    None,
                ),
            ),
            ("unknown", Usage::default()),
        ]);
        let pooled = pool(&all, NOW);
        assert_eq!(pooled.windows["five_hour"], window(0.4, NOW + 300));
        assert_eq!(pooled.windows["seven_day"], window(0.3, NOW + 9_000));
        assert_eq!(pooled.all_out_until, None);
    }

    #[test]
    fn pool_is_out_only_when_every_account_is_blocked_and_then_shows_the_soonest_unblock() {
        let blocked = |until| usage_with(&[], Some(until));
        let all_out = accounts(&[("a", blocked(NOW + 900)), ("b", blocked(NOW + 100))]);
        assert_eq!(pool(&all_out, NOW).all_out_until, Some(NOW + 100));
        let one_free = accounts(&[("a", blocked(NOW + 900)), ("b", blocked(NOW - 1))]);
        assert_eq!(pool(&one_free, NOW).all_out_until, None);
        assert_eq!(pool(&[], NOW), Pool::default());
    }

    #[test]
    fn block_end_prefers_the_reported_time_then_full_windows_then_a_short_wait() {
        let windows: BTreeMap<_, _> = [
            ("five_hour".to_owned(), window(1.0, NOW + 100)),
            ("seven_day".to_owned(), window(0.3, NOW + 9_000)),
            ("old".to_owned(), window(1.0, NOW - 5)),
        ]
        .into();
        assert_eq!(block_end(&windows, Some(NOW + 7), NOW), NOW + 7);
        assert_eq!(block_end(&windows, None, NOW), NOW + 100);
        assert_eq!(block_end(&BTreeMap::new(), None, NOW), NOW + 3600);
    }

    #[test]
    fn state_file_format_round_trips_and_tolerates_missing_fields() {
        let usage = usage_with(&[("five_hour", window(0.4, 1_796_706_000))], Some(7));
        let json = serde_json::to_string(&usage).expect("serialize");
        assert_eq!(serde_json::from_str::<Usage>(&json).expect("parse"), usage);
        assert_eq!(
            serde_json::from_str::<Usage>("{}").expect("parse"),
            Usage::default()
        );
    }
}
