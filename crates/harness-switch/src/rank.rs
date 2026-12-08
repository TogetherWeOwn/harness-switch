//! Which account a session should start on. Pure: no I/O.
//!
//! Every strategy first leaves out accounts that are blocked, cordoned or already tried, then orders the rest by
//! `priority` (lowest first), by whether the account's short window still has room for a new session, by whether a
//! burst of sessions just started there, and only then by the strategy's own key.

use serde::Deserialize;

use crate::usage::{AccountId, Usage, Window};

/// How a new session chooses among usable accounts of the same priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Strategy {
    /// Earliest deadline first: the account whose weekly window resets (or whose `ends_at` comes) soonest, so
    /// weekly usage that would expire unspent is spent first. Accounts with no weekly reading come last.
    #[default]
    DrainSoonest,
    /// The account with the most usage left on its tightest window.
    MostHeadroom,
    /// The first account in config order that can take the session.
    FillFirst,
}

impl Strategy {
    pub fn name(self) -> &'static str {
        match self {
            Self::DrainSoonest => "drain-soonest",
            Self::MostHeadroom => "most-headroom",
            Self::FillFirst => "fill-first",
        }
    }
}

/// The picking rules of one CLI, from its config table.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rules {
    pub strategy: Strategy,
    /// A new session avoids an account whose short window is used this much or more, unless every account is.
    pub new_session_max_used: f64,
    /// After this many sessions start on one account within a minute, the next ones prefer another account
    /// of the same priority. 0 turns this off.
    pub storm_starts_per_minute: u32,
    /// A new session may go to an account whose short window is idle, so its countdown starts.
    pub prime_idle_windows: bool,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            strategy: Strategy::DrainSoonest,
            new_session_max_used: 0.95,
            storm_starts_per_minute: 4,
            prime_idle_windows: true,
        }
    }
}

/// One account as the ranking sees it.
#[derive(Debug, Clone, Copy)]
pub struct Candidate<'a> {
    pub id: &'a AccountId,
    pub usage: &'a Usage,
    pub priority: i64,
    pub ends_at: Option<i64>,
    pub cordon: bool,
    /// Sessions that started on this account in the last minute.
    pub recent_starts: u32,
}

/// Model families that have their own weekly bucket, as in `seven_day_opus`.
const MODEL_FAMILIES: [&str; 4] = ["opus", "sonnet", "haiku", "fable"];

/// Whether a window name is a weekly one: Claude's `seven_day*`, Codex's `secondary`.
pub fn is_weekly(name: &str) -> bool {
    name.starts_with("seven_day") || name == "secondary"
}

/// The model family a window belongs to, as `opus` for `seven_day_opus`.
fn family(name: &str) -> Option<&str> {
    name.strip_prefix("seven_day_")
        .filter(|family| MODEL_FAMILIES.contains(family))
}

/// Whether a window limits `model`. A model family's own bucket limits only that family; with no model known it
/// limits every session.
fn limits(name: &str, model: Option<&str>) -> bool {
    match (family(name), model) {
        (Some(family), Some(model)) => model.to_ascii_lowercase().contains(family),
        _ => true,
    }
}

fn live<'u>(
    usage: &'u Usage,
    model: Option<&'u str>,
    now: i64,
) -> impl Iterator<Item = (&'u str, &'u Window)> {
    usage
        .windows
        .iter()
        .filter(move |(name, window)| window.resets_at > now && limits(name, model))
        .map(|(name, window)| (name.as_str(), window))
}

fn is_blocked(usage: &Usage, now: i64) -> bool {
    usage.blocked_until.is_some_and(|until| until > now)
}

/// Remaining fraction of the tightest window that limits `model`, or `None` while the account is blocked.
pub fn headroom(usage: &Usage, model: Option<&str>, now: i64) -> Option<f64> {
    if is_blocked(usage, now) {
        return None;
    }
    let used = live(usage, model, now)
        .map(|(_, window)| window.used.clamp(0.0, 1.0))
        .fold(0.0, f64::max);
    Some(1.0 - used)
}

/// How full the short (non-weekly) windows are.
fn short_used(usage: &Usage, model: Option<&str>, now: i64) -> f64 {
    live(usage, model, now)
        .filter(|(name, _)| !is_weekly(name))
        .map(|(_, window)| window.used.clamp(0.0, 1.0))
        .fold(0.0, f64::max)
}

/// When this account's unspent weekly usage is lost: its weekly reset, or its end date when that comes first.
pub fn deadline(usage: &Usage, model: Option<&str>, ends_at: Option<i64>, now: i64) -> Option<i64> {
    let weekly = live(usage, model, now)
        .filter(|(name, _)| is_weekly(name))
        .map(|(_, window)| window.resets_at)
        .min();
    let ends = ends_at.filter(|&end| end > now);
    match (weekly, ends) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (one, other) => one.or(other),
    }
}

/// Whether a session already bound to this account can keep running there. With no model known, a full model
/// family bucket does not move the session: it may not use that family, and a real rejection still switches it.
pub fn can_continue(usage: &Usage, model: Option<&str>, now: i64) -> bool {
    !is_blocked(usage, now)
        && live(usage, model, now)
            .filter(|(name, _)| model.is_some() || family(name).is_none())
            .all(|(_, window)| window.used < 1.0)
}

/// Whether new sessions may start here: not cordoned and not past its end date.
pub fn takes_new_sessions(cand: &Candidate<'_>, now: i64) -> bool {
    !cand.cordon && cand.ends_at.is_none_or(|end| end > now)
}

/// Indices of the accounts a new session may start on, best first. Blocked, cordoned and ended accounts are left out.
pub fn order(cands: &[Candidate<'_>], rules: &Rules, model: Option<&str>, now: i64) -> Vec<usize> {
    let mut ranked: Vec<(usize, f64)> = cands
        .iter()
        .enumerate()
        .filter(|(_, cand)| takes_new_sessions(cand, now))
        .filter_map(|(index, cand)| Some((index, headroom(cand.usage, model, now)?)))
        .filter(|&(_, room)| room > 0.0)
        .collect();
    let storm = rules.storm_starts_per_minute;
    ranked.sort_by(|&(a, room_a), &(b, room_b)| {
        let (ca, cb) = (&cands[a], &cands[b]);
        let full =
            |cand: &Candidate<'_>| short_used(cand.usage, model, now) >= rules.new_session_max_used;
        let busy = |cand: &Candidate<'_>| storm > 0 && cand.recent_starts >= storm;
        let due = |cand: &Candidate<'_>| {
            deadline(cand.usage, model, cand.ends_at, now).unwrap_or(i64::MAX)
        };
        ca.priority
            .cmp(&cb.priority)
            .then(full(ca).cmp(&full(cb)))
            .then(busy(ca).cmp(&busy(cb)))
            .then_with(|| match rules.strategy {
                Strategy::DrainSoonest => due(ca).cmp(&due(cb)).then(room_b.total_cmp(&room_a)),
                Strategy::MostHeadroom => room_b.total_cmp(&room_a),
                Strategy::FillFirst => std::cmp::Ordering::Equal,
            })
            .then(a.cmp(&b))
    });
    ranked.into_iter().map(|(index, _)| index).collect()
}

/// The best account for a new session that is not in `exclude`.
pub fn pick<'a>(
    cands: &[Candidate<'a>],
    rules: &Rules,
    model: Option<&str>,
    now: i64,
    exclude: &[AccountId],
) -> Option<&'a AccountId> {
    order(cands, rules, model, now)
        .into_iter()
        .map(|index| cands[index].id)
        .find(|id| !exclude.contains(id))
}

/// What the CLI's own readings say about an account's short window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortWindow {
    /// A short window is counting down.
    Running,
    /// Not counting: the account never ran here, or its short window reset with no reading since.
    Idle,
    /// The latest reading did not name a short window (Claude reports only the weekly one past its warning).
    Unknown,
}

impl ShortWindow {
    pub fn name(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Idle => "idle",
            Self::Unknown => "unknown",
        }
    }
}

pub fn short_window(usage: &Usage, now: i64) -> ShortWindow {
    if usage.updated_at == 0 && usage.windows.is_empty() {
        return ShortWindow::Idle;
    }
    let last_reset = usage
        .windows
        .iter()
        .filter(|(name, _)| !is_weekly(name))
        .map(|(_, window)| window.resets_at)
        .max();
    match last_reset {
        Some(reset) if reset > now => ShortWindow::Running,
        Some(reset) if usage.updated_at <= reset => ShortWindow::Idle,
        _ => ShortWindow::Unknown,
    }
}

/// Priming skips an account whose weekly window is this full: its short window would bring back little.
pub const PRIME_MAX_WEEKLY_USED: f64 = 0.9;

/// The account a new session should prime: the best-ranked open account of the top priority whose short window
/// is idle, whose weekly windows have room, and that was not primed recently. `None` when that account is the
/// strategy's own pick, which starts its window anyway.
pub fn prime(
    cands: &[Candidate<'_>],
    rules: &Rules,
    model: Option<&str>,
    now: i64,
    recently_primed: &[AccountId],
) -> Option<usize> {
    let ranked = order(cands, rules, model, now);
    let best = *ranked.first()?;
    let top = cands[best].priority;
    let index = ranked.into_iter().find(|&index| {
        let cand = &cands[index];
        cand.priority == top
            && !recently_primed.contains(cand.id)
            && short_window(cand.usage, now) == ShortWindow::Idle
            && live(cand.usage, model, now)
                .filter(|(name, _)| is_weekly(name))
                .all(|(_, window)| window.used < PRIME_MAX_WEEKLY_USED)
    })?;
    (index != best).then_some(index)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_000_000;
    const DAY: i64 = 86_400;

    struct Pool {
        ids: Vec<AccountId>,
        usages: Vec<Usage>,
    }

    fn usage(windows: &[(&str, f64, i64)], blocked_until: Option<i64>) -> Usage {
        Usage {
            windows: windows
                .iter()
                .map(|&(name, used, resets_at)| (name.to_owned(), Window { used, resets_at }))
                .collect(),
            blocked_until,
            updated_at: 0,
        }
    }

    impl Pool {
        fn new(entries: Vec<(&str, Usage)>) -> Self {
            let (ids, usages) = entries
                .into_iter()
                .map(|(name, usage)| (AccountId::new(name), usage))
                .unzip();
            Self { ids, usages }
        }

        fn cands(&self) -> Vec<Candidate<'_>> {
            self.ids
                .iter()
                .zip(&self.usages)
                .map(|(id, usage)| Candidate {
                    id,
                    usage,
                    priority: 0,
                    ends_at: None,
                    cordon: false,
                    recent_starts: 0,
                })
                .collect()
        }
    }

    fn first(cands: &[Candidate<'_>], rules: &Rules) -> Option<String> {
        pick(cands, rules, Some("claude-opus-5-5"), NOW, &[]).map(|id| id.to_string())
    }

    fn rules(strategy: Strategy) -> Rules {
        Rules {
            strategy,
            ..Rules::default()
        }
    }

    /// The server's shape on 2026-12-08: one account nearly spent but resetting in 3.5 days, one half used
    /// resetting in 4, one fresh resetting in 6.
    fn spread() -> Pool {
        Pool::new(vec![
            ("fresh", usage(&[("seven_day", 0.02, NOW + 6 * DAY)], None)),
            ("nearly", usage(&[("seven_day", 0.92, NOW + 3 * DAY)], None)),
            ("half", usage(&[("seven_day", 0.79, NOW + 4 * DAY)], None)),
        ])
    }

    #[test]
    fn drain_soonest_spends_the_window_that_resets_first() {
        let pool = spread();
        assert_eq!(
            first(&pool.cands(), &Rules::default()).as_deref(),
            Some("nearly")
        );
        assert_eq!(
            first(&pool.cands(), &rules(Strategy::MostHeadroom)).as_deref(),
            Some("fresh")
        );
        assert_eq!(
            first(&pool.cands(), &rules(Strategy::FillFirst)).as_deref(),
            Some("fresh")
        );
    }

    #[test]
    fn an_end_date_counts_as_the_deadline_when_it_comes_first() {
        let pool = spread();
        let mut cands = pool.cands();
        cands[0].ends_at = Some(NOW + DAY);
        assert_eq!(first(&cands, &Rules::default()).as_deref(), Some("fresh"));
        cands[0].ends_at = Some(NOW - DAY);
        assert_eq!(first(&cands, &Rules::default()).as_deref(), Some("nearly"));
        cands[1].ends_at = Some(NOW);
        assert_eq!(
            first(&cands, &Rules::default()).as_deref(),
            Some("half"),
            "an account past its end date takes no new sessions"
        );
    }

    #[test]
    fn accounts_without_a_weekly_reading_come_after_known_ones() {
        let pool = Pool::new(vec![
            ("unknown", Usage::default()),
            ("known", usage(&[("seven_day", 0.5, NOW + 5 * DAY)], None)),
        ]);
        assert_eq!(
            first(&pool.cands(), &Rules::default()).as_deref(),
            Some("known")
        );
    }

    #[test]
    fn priority_beats_the_strategy_and_cordon_and_blocks_leave_an_account_out() {
        let pool = spread();
        let mut cands = pool.cands();
        cands[1].priority = 1;
        assert_eq!(first(&cands, &Rules::default()).as_deref(), Some("half"));
        cands[2].cordon = true;
        assert_eq!(first(&cands, &Rules::default()).as_deref(), Some("fresh"));
        let blocked = Pool::new(vec![("a", usage(&[], Some(NOW + 1)))]);
        assert_eq!(first(&blocked.cands(), &Rules::default()), None);
    }

    #[test]
    fn a_new_session_avoids_a_nearly_full_short_window_unless_every_account_is() {
        let pool = Pool::new(vec![
            (
                "hot",
                usage(
                    &[
                        ("five_hour", 0.97, NOW + 3600),
                        ("seven_day", 0.3, NOW + DAY),
                    ],
                    None,
                ),
            ),
            (
                "cool",
                usage(
                    &[
                        ("five_hour", 0.10, NOW + 3600),
                        ("seven_day", 0.3, NOW + 5 * DAY),
                    ],
                    None,
                ),
            ),
        ]);
        assert_eq!(
            first(&pool.cands(), &Rules::default()).as_deref(),
            Some("cool")
        );
        let off = Rules {
            new_session_max_used: 1.0,
            ..Rules::default()
        };
        assert_eq!(first(&pool.cands(), &off).as_deref(), Some("hot"));
        let mut cands = pool.cands();
        cands[1].cordon = true;
        assert_eq!(first(&cands, &Rules::default()).as_deref(), Some("hot"));
    }

    #[test]
    fn a_burst_of_starts_spills_onto_the_next_account() {
        let pool = spread();
        let mut cands = pool.cands();
        cands[1].recent_starts = 4;
        assert_eq!(first(&cands, &Rules::default()).as_deref(), Some("half"));
        cands[2].recent_starts = 4;
        cands[0].recent_starts = 4;
        assert_eq!(first(&cands, &Rules::default()).as_deref(), Some("nearly"));
        let off = Rules {
            storm_starts_per_minute: 0,
            ..Rules::default()
        };
        assert_eq!(first(&cands, &off).as_deref(), Some("nearly"));
    }

    #[test]
    fn another_model_family_bucket_does_not_limit_this_model() {
        let pool = Pool::new(vec![(
            "a",
            usage(
                &[
                    ("seven_day_sonnet", 1.0, NOW + DAY),
                    ("seven_day", 0.4, NOW + 2 * DAY),
                ],
                None,
            ),
        )]);
        let room = headroom(&pool.usages[0], Some("claude-opus-5-5"), NOW).expect("open");
        assert!((room - 0.6).abs() < 1e-9);
        assert_eq!(headroom(&pool.usages[0], Some("sonnet"), NOW), Some(0.0));
        assert_eq!(headroom(&pool.usages[0], None, NOW), Some(0.0));
        assert!(
            can_continue(&pool.usages[0], None, NOW),
            "a bound session with no model named is not moved for a full family bucket"
        );
        assert!(!can_continue(
            &pool.usages[0],
            Some("claude-sonnet-5-5"),
            NOW
        ));
        assert_eq!(
            deadline(&pool.usages[0], Some("opus"), None, NOW),
            Some(NOW + 2 * DAY)
        );
    }

    #[test]
    fn excluded_accounts_are_skipped_and_full_ones_cannot_continue() {
        let pool = spread();
        let cands = pool.cands();
        let exclude = [AccountId::new("nearly")];
        let next = pick(&cands, &Rules::default(), None, NOW, &exclude);
        assert_eq!(next.map(AccountId::as_str), Some("half"));
        assert!(!can_continue(
            &usage(&[("five_hour", 1.0, NOW + 9)], None),
            None,
            NOW
        ));
        assert!(can_continue(
            &usage(&[("five_hour", 1.0, NOW)], None),
            None,
            NOW
        ));
    }

    fn read_at(mut usage: Usage, updated_at: i64) -> Usage {
        usage.updated_at = updated_at;
        usage
    }

    #[test]
    fn the_short_window_state_comes_only_from_the_clis_readings() {
        let week = ("seven_day", 0.3, NOW + DAY);
        assert_eq!(
            short_window(&Usage::default(), NOW),
            ShortWindow::Idle,
            "never ran here"
        );
        let live = read_at(usage(&[("five_hour", 0.0, NOW + 10), week], None), NOW - 5);
        assert_eq!(short_window(&live, NOW), ShortWindow::Running);
        let reset = read_at(usage(&[("five_hour", 0.4, NOW - 10), week], None), NOW - 20);
        assert_eq!(
            short_window(&reset, NOW),
            ShortWindow::Idle,
            "reset, no reading since"
        );
        let read_since = read_at(reset.clone(), NOW - 5);
        assert_eq!(
            short_window(&read_since, NOW),
            ShortWindow::Unknown,
            "a reading after the reset that does not name the window says nothing about it"
        );
        let weekly_only = read_at(usage(&[week], None), NOW - 5);
        assert_eq!(short_window(&weekly_only, NOW), ShortWindow::Unknown);
    }

    /// `busy` drains first but its short window runs; `idle` and `spare` reset with no use since.
    fn priming_pool() -> Pool {
        let idle = |weekly: f64, due: i64| {
            read_at(
                usage(
                    &[("five_hour", 0.2, NOW - 100), ("seven_day", weekly, due)],
                    None,
                ),
                NOW - 200,
            )
        };
        Pool::new(vec![
            (
                "busy",
                read_at(
                    usage(
                        &[
                            ("five_hour", 0.5, NOW + 3600),
                            ("seven_day", 0.5, NOW + DAY),
                        ],
                        None,
                    ),
                    NOW - 5,
                ),
            ),
            ("spare", idle(0.1, NOW + 6 * DAY)),
            ("idle", idle(0.2, NOW + 3 * DAY)),
        ])
    }

    fn primed(cands: &[Candidate<'_>], recent: &[&str]) -> Option<String> {
        let recent: Vec<_> = recent.iter().map(|name| AccountId::new(*name)).collect();
        prime(cands, &Rules::default(), None, NOW, &recent).map(|index| cands[index].id.to_string())
    }

    #[test]
    fn priming_picks_the_best_ranked_idle_account() {
        let pool = priming_pool();
        assert_eq!(
            first(&pool.cands(), &Rules::default()).as_deref(),
            Some("busy")
        );
        assert_eq!(primed(&pool.cands(), &[]).as_deref(), Some("idle"));
    }

    #[test]
    fn priming_skips_blocked_nearly_spent_and_recently_primed_accounts() {
        let mut pool = priming_pool();
        pool.usages[2].blocked_until = Some(NOW + 60);
        assert_eq!(primed(&pool.cands(), &[]).as_deref(), Some("spare"));
        pool.usages[1].windows.insert(
            "seven_day".to_owned(),
            Window {
                used: 0.9,
                resets_at: NOW + 6 * DAY,
            },
        );
        assert_eq!(
            primed(&pool.cands(), &[]),
            None,
            "at its weekly limit's edge"
        );
        let pool = priming_pool();
        assert_eq!(primed(&pool.cands(), &["idle"]).as_deref(), Some("spare"));
        assert_eq!(primed(&pool.cands(), &["idle", "spare"]), None);
    }

    #[test]
    fn priming_never_overrides_priority_or_cordon() {
        let pool = priming_pool();
        let mut cands = pool.cands();
        cands[2].priority = 1;
        cands[1].cordon = true;
        assert_eq!(primed(&cands, &[]), None);
    }
}
