//! Which account a session should start on. Pure: no I/O.
//!
//! Every strategy first leaves out accounts that are blocked, disabled, signed out, cordoned or already tried, then orders the
//! rest by whether they have the models a start may use, by `priority` (lowest first), by whether the account still has room for
//! a new session, by whether a burst of sessions just started there, and only then by the strategy's own key.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::store::Preference;
use crate::usage::{AccountId, Usage, Window};

/// How a new session chooses among usable accounts of the same priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Strategy {
    /// Start each group at the earliest remaining weekly reset or `ends_at`. Deadlines less than an hour
    /// later join that group. More headroom wins within a group. Unknown deadlines form the last group.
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
    /// The weekly windows count for `new_session_max_used` too.
    pub needs_week_room: bool,
    /// After this many sessions start on one account within a minute, the next ones prefer another account
    /// of the same priority. 0 turns this off.
    pub storm_starts_per_minute: u32,
    pub prime_idle_windows: bool,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            strategy: Strategy::DrainSoonest,
            new_session_max_used: 0.95,
            needs_week_room: false,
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

impl Candidate<'_> {
    fn at_threshold(&self, rules: &Rules, model: Option<&str>, now: i64) -> bool {
        used_against_new_session_max(self.usage, rules, model, now) >= rules.new_session_max_used
    }

    fn busy(&self, rules: &Rules) -> bool {
        rules.storm_starts_per_minute > 0 && self.recent_starts >= rules.storm_starts_per_minute
    }
}

/// Model families that have their own weekly bucket, as in `seven_day_opus`.
const MODEL_FAMILIES: [&str; 4] = ["opus", "sonnet", "haiku", "fable"];

const DAY_MINUTES: i64 = 24 * 60;

/// What kind of window this is, in the names Claude Code uses. Codex's `primary` and `secondary` say only where a window
/// stands in its answer: `primary` is 5 hours, 7 days or 30 days long, depending on the plan. So its length decides.
pub fn kind(name: &str, minutes: Option<i64>) -> &str {
    match minutes {
        None => name,
        Some(minutes) if minutes <= DAY_MINUTES => "five_hour",
        Some(minutes) if minutes <= 14 * DAY_MINUTES => "seven_day",
        Some(_) => "thirty_day",
    }
}

/// Whether a kind of window is a weekly one. Thirty days count too, so they set the deadline as a week does.
fn is_weekly(kind: &str) -> bool {
    kind.starts_with("seven_day") || kind == "thirty_day"
}

/// Where a kind of window comes by length: up to a day, a week or 30 days.
fn length(kind: &str) -> u8 {
    match kind {
        "thirty_day" => 2,
        week if is_weekly(week) => 1,
        _ => 0,
    }
}

/// The model family a window limits on its own, as `opus` for `seven_day_opus`.
pub fn family(name: &str) -> Option<&str> {
    name.strip_prefix("seven_day_")
        .filter(|family| MODEL_FAMILIES.contains(family))
}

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
        .map(|(name, window)| (kind(name, window.minutes), window))
        .filter(move |(kind, window)| window.resets_at > now && limits(kind, model))
}

fn is_out(usage: &Usage, now: i64) -> bool {
    usage.disabled()
        || usage.signed_out_at.is_some()
        || usage.blocked_until.is_some_and(|until| until > now)
}

/// Remaining fraction of the tightest window that limits `model`, or `None` while the account is blocked, disabled or
/// signed out.
pub fn headroom(usage: &Usage, model: Option<&str>, now: i64) -> Option<f64> {
    if is_out(usage, now) {
        return None;
    }
    let used = live(usage, model, now)
        .map(|(_, window)| window.used.clamp(0.0, 1.0))
        .fold(0.0, f64::max);
    Some(1.0 - used)
}

fn used_against_new_session_max(
    usage: &Usage,
    rules: &Rules,
    model: Option<&str>,
    now: i64,
) -> f64 {
    live(usage, model, now)
        .filter(|(name, _)| rules.needs_week_room || !is_weekly(name))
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
    !is_out(usage, now)
        && live(usage, model, now)
            .filter(|(name, _)| model.is_some() || family(name).is_none())
            .all(|(_, window)| window.used < 1.0)
}

/// Whether the account's plan is over, by the end date in the config.
pub fn ended(ends_at: Option<i64>, now: i64) -> bool {
    ends_at.is_some_and(|end| end <= now)
}

/// Why new sessions may not start on an account, whatever its usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Closed {
    DisabledByUser,
    DisabledByProvider,
    Cordoned,
    Ended,
}

impl Closed {
    pub fn reason(self) -> &'static str {
        match self {
            Self::DisabledByUser => "disabled by you",
            Self::DisabledByProvider => "disabled by its provider",
            Self::Cordoned => "cordoned",
            Self::Ended => "past its ends_at",
        }
    }
}

pub fn closed(cand: &Candidate<'_>, now: i64) -> Option<Closed> {
    if cand.usage.disabled_by_user {
        Some(Closed::DisabledByUser)
    } else if cand.usage.disabled_at.is_some() {
        Some(Closed::DisabledByProvider)
    } else if cand.cordon {
        Some(Closed::Cordoned)
    } else if ended(cand.ends_at, now) {
        Some(Closed::Ended)
    } else {
        None
    }
}

/// Whether new sessions may start here: not disabled, not cordoned and not past its end date.
pub fn takes_new_sessions(cand: &Candidate<'_>, now: i64) -> bool {
    closed(cand, now).is_none()
}

/// The latest reset among the full windows that limit `model` and are at least as long as `shortest`.
fn full_until(usage: &Usage, model: Option<&str>, shortest: u8, now: i64) -> Option<i64> {
    live(usage, model, now)
        .filter(|(kind, window)| window.used >= 1.0 && length(kind) >= shortest)
        .map(|(_, window)| window.resets_at)
        .max()
}

/// When a new session could run here again: the end of a live block or the latest reset among the full windows that
/// limit `model`, whichever comes later. `None` when nothing holds the account back now.
pub fn free_at(usage: &Usage, model: Option<&str>, now: i64) -> Option<i64> {
    let block = usage.blocked_until.filter(|&until| until > now);
    block.max(full_until(usage, model, 0, now))
}

/// Stands for a model that has no week of its own.
pub const OTHER_MODEL: &str = "";

/// The model whose work a window of `kind` limits.
pub fn limited_model(kind: &str) -> &str {
    family(kind).unwrap_or(OTHER_MODEL)
}

/// Whether this account has no shorter window than one of `kind`.
pub fn is_shortest(usage: &Usage, kind: &str) -> bool {
    let mut windows = usage.windows.iter();
    windows.all(|(name, window)| length(self::kind(name, window.minutes)) >= length(kind))
}

/// Until when nothing that this account's window of `kind` has left can be used, because it or a longer one is full.
pub fn spent_until(usage: &Usage, kind: &str, now: i64) -> Option<i64> {
    full_until(usage, Some(limited_model(kind)), length(kind), now)
}

/// Whether an account's plan has the models a start may use, best first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Access {
    /// It has the model the start names, or when that names none, every model that another account has.
    Has,
    /// Its CLI has not listed its models yet.
    Unknown,
    /// Another account has more models. The start names none, so it can still run here.
    Fewer,
    /// It refused the model the start names over [`REFUSED_FOR`] ago. It may have it by now, so it is asked again when no other
    /// account has room.
    Refused,
    /// It lacks the model the start names, and another account has it or may have it.
    Lacks,
}

/// How long an account that refused a model counts as one that lacks it. Nothing says when it gets the model.
const REFUSED_FOR: i64 = 3600;

fn in_pool(cand: &Candidate<'_>, now: i64) -> bool {
    takes_new_sessions(cand, now) && cand.usage.signed_out_at.is_none()
}

fn access_to(model: &str, cand: &Candidate<'_>, now: i64) -> Access {
    let models = &cand.usage.models;
    match (models.refused_at(model), models.include(model)) {
        (Some(at), _) if now - at >= REFUSED_FOR => Access::Refused,
        (None, Some(true)) => Access::Has,
        (None, None) if !cand.usage.lacks_model => Access::Unknown,
        _ => Access::Lacks,
    }
}

/// Whether a start that names `model` may run on this account, now or once it has room.
pub fn may_have(cand: &Candidate<'_>, model: Option<&str>, now: i64) -> bool {
    let lacks = |model| access_to(model, cand, now) == Access::Lacks;
    in_pool(cand, now) && !model.is_some_and(lacks)
}

/// The [`Access`] of each account. When no account in the pool can have the model a start names, the lists may be older than
/// that model, so the start goes as one that names none, and the CLI itself says what it makes of the name.
pub fn access(cands: &[Candidate<'_>], model: Option<&str>, now: i64) -> Vec<Access> {
    if let Some(model) = model
        && cands.iter().any(|cand| may_have(cand, Some(model), now))
    {
        let access = cands.iter().map(|cand| access_to(model, cand, now));
        return access.collect();
    }
    let missing = models_lacked(cands, |cand| in_pool(cand, now));
    let missing = missing.into_iter().map(|missing| match missing {
        None => Access::Unknown,
        Some(missing) if missing.is_empty() => Access::Has,
        Some(_) => Access::Fewer,
    });
    missing.collect()
}

/// The [`Access`] of each account for a remote run. Unlike [`access`], a named model never falls back to treating missing
/// models as eligible when no account has it, so a remote runner refuses instead of starting where the plan lacks the model.
pub fn remote_access(cands: &[Candidate<'_>], model: Option<&str>, now: i64) -> Vec<Access> {
    match model {
        Some(model) => cands
            .iter()
            .map(|cand| access_to(model, cand, now))
            .collect(),
        None => access(cands, None, now),
    }
}

/// Per account, the ids of the models that another one has and it does not, also one that is out of rotation. `None` while its
/// own are not known.
pub fn missing_models<'a>(cands: &[Candidate<'a>]) -> Vec<Option<BTreeSet<&'a str>>> {
    models_lacked(cands, |_| true)
}

/// Per account, the ids of the models that one of the `others` has and it does not. `None` while its own are not known.
fn models_lacked<'a>(
    cands: &[Candidate<'a>],
    others: impl Fn(&Candidate<'a>) -> bool,
) -> Vec<Option<BTreeSet<&'a str>>> {
    let known = |cand: &Candidate<'a>| Some(cand.usage.models.known.as_ref()?.keys());
    let all: BTreeSet<&str> = cands
        .iter()
        .filter(|cand| others(cand))
        .filter_map(known)
        .flatten()
        .map(String::as_str)
        .collect();
    let missing = |cand| {
        let own: BTreeSet<&str> = known(cand)?.map(String::as_str).collect();
        Some(all.difference(&own).copied().collect())
    };
    cands.iter().map(missing).collect()
}

/// Whether a start that names `model` may not be given to this account: its plan lacks the model, or is not known to
/// have it while an account that is more likely to is among the `ranked` ones.
fn unfit(access: &[Access], index: usize, ranked: &[usize], model: Option<&str>) -> bool {
    match access[index] {
        Access::Lacks => true,
        own @ (Access::Unknown | Access::Refused) => {
            model.is_some() && ranked.iter().any(|&it| access[it] < own)
        }
        Access::Has | Access::Fewer => false,
    }
}

/// When no account a new session may use has room: the one that frees up first, and when. Ties go by config order. A
/// signed-out one comes last, so its CLI's own error shows only when no account is signed in.
pub fn soonest_free(
    cands: &[Candidate<'_>],
    model: Option<&str>,
    now: i64,
) -> Option<(usize, i64)> {
    let access = access(cands, model, now);
    cands
        .iter()
        .enumerate()
        .filter(|&(index, cand)| takes_new_sessions(cand, now) && access[index] != Access::Lacks)
        .map(|(index, cand)| (index, free_at(cand.usage, model, now).unwrap_or(now)))
        .min_by_key(|&(index, at)| (cands[index].usage.signed_out_at.is_some(), at, index))
}

/// Indices of the accounts a new session may start on, best first. Blocked, disabled, signed-out, cordoned and ended accounts
/// are left out, and those that lack the model.
pub fn order(cands: &[Candidate<'_>], rules: &Rules, model: Option<&str>, now: i64) -> Vec<usize> {
    order_excluding(cands, rules, model, now, &[])
}

pub(crate) fn order_with_access(
    cands: &[Candidate<'_>],
    access: &[Access],
    rules: &Rules,
    model: Option<&str>,
    now: i64,
    exclude: &[AccountId],
) -> Vec<usize> {
    struct Ranked {
        index: usize,
        precedence: (Access, i64, bool, bool),
        due: Option<i64>,
        room: f64,
    }

    let mut ranked: Vec<_> = cands
        .iter()
        .enumerate()
        .filter(|&(index, cand)| takes_new_sessions(cand, now) && access[index] != Access::Lacks)
        .filter(|(_, cand)| !exclude.contains(cand.id))
        .filter_map(|(index, cand)| {
            let room = headroom(cand.usage, model, now).filter(|&room| room > 0.0)?;
            let precedence = (
                access[index],
                cand.priority,
                cand.at_threshold(rules, model, now),
                cand.busy(rules),
            );
            let due = match rules.strategy {
                Strategy::DrainSoonest => deadline(cand.usage, model, cand.ends_at, now),
                Strategy::MostHeadroom | Strategy::FillFirst => None,
            };
            Some(Ranked {
                index,
                precedence,
                due,
                room,
            })
        })
        .collect();
    ranked.sort_by_key(|row| (row.precedence, row.due.is_none(), row.due));

    if rules.strategy != Strategy::FillFirst {
        let mut rest = ranked.as_mut_slice();
        while let Some(first) = rest.first() {
            let size = rest
                .iter()
                .take_while(|row| {
                    row.precedence == first.precedence
                        && match (first.due, row.due) {
                            (Some(anchor), Some(due)) => due.abs_diff(anchor) < 3600,
                            (None, None) => true,
                            _ => false,
                        }
                })
                .count();
            let (group, tail) = rest.split_at_mut(size);
            group.sort_by(|a, b| b.room.total_cmp(&a.room).then(a.index.cmp(&b.index)));
            rest = tail;
        }
    }
    ranked.into_iter().map(|row| row.index).collect()
}

fn order_excluding(
    cands: &[Candidate<'_>],
    rules: &Rules,
    model: Option<&str>,
    now: i64,
    exclude: &[AccountId],
) -> Vec<usize> {
    let access = access(cands, model, now);
    order_with_access(cands, &access, rules, model, now, exclude)
}

/// The best account for a new session that is not in `exclude`.
pub fn pick<'a>(
    cands: &[Candidate<'a>],
    rules: &Rules,
    model: Option<&str>,
    now: i64,
    exclude: &[AccountId],
) -> Option<&'a AccountId> {
    order_excluding(cands, rules, model, now, exclude)
        .first()
        .map(|&index| cands[index].id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ShortWindow {
    Running,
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
        .filter(|(name, window)| !is_weekly(kind(name, window.minutes)))
        .map(|(_, window)| window.resets_at)
        .max();
    match last_reset {
        Some(reset) if reset > now => ShortWindow::Running,
        // The CLI said that nothing has used it, or it reset and no reading came in since.
        Some(reset) if reset == 0 || usage.updated_at <= reset => ShortWindow::Idle,
        _ => ShortWindow::Unknown,
    }
}

pub const PRIME_MAX_WEEKLY_USED: f64 = 0.9;

fn prime_with_access(
    cands: &[Candidate<'_>],
    access: &[Access],
    ranked: &[usize],
    model: Option<&str>,
    now: i64,
    recently_primed: &[AccountId],
) -> Option<usize> {
    let best = *ranked.first()?;
    let top = cands[best].priority;
    let index = ranked.iter().copied().find(|&index| {
        let cand = &cands[index];
        cand.priority == top
            && access[index] == access[best]
            && !recently_primed.contains(cand.id)
            && short_window(cand.usage, now) == ShortWindow::Idle
            && live(cand.usage, model, now)
                .filter(|(name, _)| is_weekly(name))
                .all(|(_, window)| window.used < PRIME_MAX_WEEKLY_USED)
    })?;
    (index != best).then_some(index)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum NextReason {
    Rank,
    Prime,
    Preference,
    Fallback,
}

pub struct Selection {
    pub order: Vec<usize>,
    pub next: Option<(usize, NextReason)>,
    pub skipped: Option<&'static str>,
}

#[allow(clippy::too_many_arguments)]
fn preferred_with_access(
    preference: &Preference,
    cands: &[Candidate<'_>],
    access: &[Access],
    ranked: &[usize],
    rules: &Rules,
    model: Option<&str>,
    now: i64,
    exclude: &[AccountId],
) -> Result<usize, &'static str> {
    let index = cands
        .iter()
        .position(|c| *c.id == preference.account)
        .ok_or("not in pool")?;
    let cand = &cands[index];
    if exclude.contains(cand.id) {
        return Err("excluded");
    }
    if let Some(closed) = closed(cand, now) {
        return Err(closed.reason());
    }
    if cand.usage.signed_out_at.is_some() {
        return Err("signed out");
    }
    if cand.usage.blocked_until.is_some_and(|until| until > now) {
        return Err("blocked");
    }
    if unfit(access, index, ranked, model) {
        return Err("its plan is not known to have the model");
    }
    if !ranked.contains(&index) {
        return Err("usage limit reached");
    }
    if cand.at_threshold(rules, model, now)
        && ranked
            .iter()
            .any(|&i| !cands[i].at_threshold(rules, model, now))
    {
        return Err("new_session_max_used");
    }
    if cand.busy(rules) && ranked.iter().any(|&i| !cands[i].busy(rules)) {
        return Err("storm_starts_per_minute");
    }
    Ok(index)
}

#[allow(clippy::too_many_arguments)]
fn select_with_access(
    cands: &[Candidate<'_>],
    access: &[Access],
    rules: &Rules,
    model: Option<&str>,
    now: i64,
    exclude: &[AccountId],
    preference: Option<&Preference>,
    primes: Option<&crate::sessions::Primes>,
    allow_fallback: bool,
) -> Selection {
    let order = order_with_access(cands, access, rules, model, now, exclude);
    let active = preference.filter(|pref| pref.expires_at.is_none_or(|until| until > now));
    let skipped = match active {
        Some(pref) => {
            match preferred_with_access(pref, cands, access, &order, rules, model, now, exclude) {
                Ok(index) => {
                    return Selection {
                        order,
                        next: Some((index, NextReason::Preference)),
                        skipped: None,
                    };
                }
                Err(reason) => Some(reason),
            }
        }
        None => preference.map(|_| "expired"),
    };
    let alternatives = active.map(|pref| {
        order
            .iter()
            .copied()
            .filter(|&i| *cands[i].id != pref.account)
            .collect::<Vec<_>>()
    });
    let ranked = alternatives.as_deref().unwrap_or(&order);
    let prime = primes
        .filter(|p| rules.prime_idle_windows && p.slot_free)
        .and_then(|p| {
            let recent: Vec<_> = p.accounts.keys().cloned().collect();
            prime_with_access(cands, access, ranked, model, now, &recent)
        });
    let next = prime
        .map(|index| (index, NextReason::Prime))
        .or_else(|| ranked.first().map(|&index| (index, NextReason::Rank)))
        .or_else(|| {
            allow_fallback
                .then(|| {
                    soonest_free(cands, model, now).map(|(index, _)| (index, NextReason::Fallback))
                })
                .flatten()
        });
    Selection {
        order,
        next,
        skipped,
    }
}

pub fn select(
    cands: &[Candidate<'_>],
    rules: &Rules,
    model: Option<&str>,
    now: i64,
    preference: Option<&Preference>,
    primes: Option<&crate::sessions::Primes>,
) -> Selection {
    let access = access(cands, model, now);
    select_with_access(
        cands,
        &access,
        rules,
        model,
        now,
        &[],
        preference,
        primes,
        true,
    )
}

/// Like [`select`], using precomputed `access`, excluding `exclude`, and never falling back to a blocked/full account.
#[allow(clippy::too_many_arguments)]
pub fn select_eligible(
    cands: &[Candidate<'_>],
    access: &[Access],
    rules: &Rules,
    model: Option<&str>,
    now: i64,
    exclude: &[AccountId],
    preference: Option<&Preference>,
    primes: Option<&crate::sessions::Primes>,
) -> Selection {
    select_with_access(
        cands, access, rules, model, now, exclude, preference, primes, false,
    )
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
                .map(|&(name, used, resets_at)| (name.to_owned(), Window::new(used, resets_at)))
                .collect(),
            blocked_until,
            ..Usage::default()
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

    #[test]
    fn preference_respects_model_windows_and_weekly_room() {
        let pref = Preference {
            account: AccountId::new("b"),
            expires_at: None,
        };
        let pool = Pool::new(vec![
            ("a", Usage::default()),
            (
                "b",
                usage(
                    &[
                        ("seven_day_opus", 1.0, NOW + DAY),
                        ("seven_day", 0.96, NOW + DAY),
                    ],
                    None,
                ),
            ),
        ]);
        let next = |model, needs_week_room| {
            let rules = Rules {
                needs_week_room,
                ..Rules::default()
            };
            select(&pool.cands(), &rules, model, NOW, Some(&pref), None).next
        };
        assert_eq!(next(Some("opus"), false), Some((0, NextReason::Rank)));
        assert_eq!(next(None, false), Some((0, NextReason::Rank)));
        assert_eq!(
            next(Some("sonnet"), false),
            Some((1, NextReason::Preference))
        );
        assert_eq!(next(Some("sonnet"), true), Some((0, NextReason::Rank)));
    }

    #[test]
    fn preference_has_no_exception_to_hard_limits_even_when_everyone_is_busy() {
        let pref = Preference {
            account: AccountId::new("b"),
            expires_at: None,
        };
        let near = usage(&[("five_hour", 0.99, NOW + DAY)], None);
        let mut pool = Pool::new(vec![("a", near.clone()), ("b", near)]);
        let rules = Rules::default();
        let pick = |pool: &Pool, cordon, ends_at| {
            let mut cands = pool.cands();
            for c in &mut cands {
                c.recent_starts = rules.storm_starts_per_minute;
            }
            cands[1].cordon = cordon;
            cands[1].ends_at = ends_at;
            select(&cands, &rules, None, NOW, Some(&pref), None).next
        };
        let fallback = Some((0, NextReason::Rank));
        assert_eq!(pick(&pool, false, None), Some((1, NextReason::Preference)));
        assert_eq!(pick(&pool, true, None), fallback);
        assert_eq!(pick(&pool, false, Some(NOW)), fallback);
        for unavailable in [
            Usage {
                disabled_at: Some(NOW),
                ..Usage::default()
            },
            Usage {
                signed_out_at: Some(NOW),
                ..Usage::default()
            },
            usage(&[], Some(NOW + 1)),
            usage(&[("seven_day", 1.0, NOW + DAY)], None),
        ] {
            pool.usages[1] = unavailable;
            assert_eq!(pick(&pool, false, None), fallback);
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
    fn drain_soonest_prefers_more_room_less_than_an_hour_after_the_first_reset() {
        let reset = 12 * DAY - 34;
        for (gap, expected) in [(68, "B"), (3599, "B"), (3600, "A")] {
            let pool = Pool::new(vec![
                ("A", usage(&[("seven_day", 0.19, reset)], None)),
                ("B", usage(&[("seven_day", 0.02, reset + gap)], None)),
            ]);
            assert_eq!(
                first(&pool.cands(), &Rules::default()).as_deref(),
                Some(expected),
                "{gap} seconds apart"
            );
        }
    }

    #[test]
    fn drain_soonest_anchors_each_group_at_its_earliest_deadline() {
        let reset = NOW + DAY;
        let pool = Pool::new(vec![
            ("C", usage(&[("seven_day", 0.1, reset + 4800)], None)),
            ("A", usage(&[("seven_day", 0.5, reset)], None)),
            ("B", usage(&[("seven_day", 0.3, reset + 2400)], None)),
        ]);
        let mut cands = pool.cands();
        assert_eq!(order(&cands, &Rules::default(), None, NOW), [2, 1, 0]);
        let exclude = [AccountId::new("A")];
        let next = pick(&cands, &Rules::default(), None, NOW, &exclude);
        assert_eq!(next.map(AccountId::as_str), Some("C"));
        cands[1].priority = -1;
        assert_eq!(order(&cands, &Rules::default(), None, NOW), [1, 0, 2]);
    }

    #[test]
    fn drain_soonest_breaks_equal_room_ties_by_config_order() {
        let pool = Pool::new(vec![
            ("first", usage(&[("seven_day", 0.3, NOW + DAY)], None)),
            ("second", usage(&[("seven_day", 0.3, NOW + 2 * DAY)], None)),
        ]);
        let mut cands = pool.cands();
        cands[1].ends_at = Some(NOW + DAY - 1);
        assert_eq!(order(&cands, &Rules::default(), None, NOW), [0, 1]);
        cands[1].ends_at = Some(NOW + DAY - 3600);
        assert_eq!(order(&cands, &Rules::default(), None, NOW), [1, 0]);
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
            ("known", usage(&[("seven_day", 0.5, i64::MAX)], None)),
        ]);
        assert_eq!(
            first(&pool.cands(), &Rules::default()).as_deref(),
            Some("known")
        );
    }

    #[test]
    fn priority_beats_the_strategy_and_cordon_blocks_and_disablement_leave_an_account_out() {
        let pool = spread();
        let mut cands = pool.cands();
        cands[1].priority = 1;
        assert_eq!(first(&cands, &Rules::default()).as_deref(), Some("half"));
        cands[2].cordon = true;
        assert_eq!(first(&cands, &Rules::default()).as_deref(), Some("fresh"));
        let blocked = Pool::new(vec![("a", usage(&[], Some(NOW + 1)))]);
        assert_eq!(first(&blocked.cands(), &Rules::default()), None);
        let by_provider = Usage {
            disabled_at: Some(NOW - DAY),
            ..usage(&[], None)
        };
        let by_user = Usage {
            disabled_by_user: true,
            ..usage(&[], None)
        };
        for disabled in [by_provider, by_user] {
            assert!(!can_continue(&disabled, None, NOW), "{disabled:?}");
            assert_eq!(headroom(&disabled, None, NOW), None, "{disabled:?}");
            let disabled = Pool::new(vec![("a", disabled)]);
            assert_eq!(first(&disabled.cands(), &Rules::default()), None);
        }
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
    fn a_model_that_no_account_in_the_pool_lists_says_nothing_about_their_order() {
        let with = |ids: &[&str]| {
            let listed = ids.iter().map(|id| ((*id).to_owned(), (*id).to_owned()));
            Usage {
                models: crate::usage::Models::default().replaced(listed.collect(), NOW),
                ..Usage::default()
            }
        };
        let signed_out = Usage {
            signed_out_at: Some(NOW),
            ..with(&["small", "large", "new"])
        };
        let pool = Pool::new(vec![
            ("few", with(&["small"])),
            ("all", with(&["small", "large"])),
            ("gone", signed_out),
        ]);
        let ranked = |model| order(&pool.cands(), &Rules::default(), model, NOW);
        assert_eq!(ranked(Some("large")), [1]);
        assert_eq!(ranked(Some("small")), [0, 1]);
        assert_eq!(ranked(Some("new")), ranked(None));
        assert_eq!(ranked(None), [1, 0]);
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
    fn a_codex_window_is_what_its_length_says() {
        for (minutes, expected) in [
            (Some(300), "five_hour"),
            (Some(1_440), "five_hour"),
            (Some(10_079), "seven_day"),
            (Some(10_080), "seven_day"),
            (Some(43_200), "thirty_day"),
            (None, "primary"),
        ] {
            assert_eq!(kind("primary", minutes), expected, "{minutes:?}");
        }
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

    #[test]
    fn with_no_room_anywhere_the_account_that_frees_first_is_used_and_shown() {
        let full = |resets_at| usage(&[("seven_day", 1.0, resets_at)], None);
        let blocked = |until| usage(&[], Some(until));
        for (why, a, b, expected) in [
            (
                "full windows",
                full(NOW + 9_900),
                full(NOW + 3_100),
                ("b", NOW + 3_100),
            ),
            (
                "reversed",
                full(NOW + 3_100),
                full(NOW + 9_900),
                ("a", NOW + 3_100),
            ),
            (
                "blocks",
                blocked(NOW + 9_900),
                blocked(NOW + 3_100),
                ("b", NOW + 3_100),
            ),
            (
                "a full window outlasts the block",
                usage(&[("seven_day", 1.0, NOW + 9_900)], Some(NOW + 100)),
                blocked(NOW + 3_100),
                ("b", NOW + 3_100),
            ),
            (
                "an expired full window holds nothing",
                usage(&[("seven_day", 1.0, NOW - 5)], Some(NOW + 200)),
                full(NOW + 3_100),
                ("a", NOW + 200),
            ),
            (
                "another model's bucket holds nothing",
                usage(
                    &[
                        ("seven_day_sonnet", 1.0, NOW + 9_900),
                        ("five_hour", 1.0, NOW + 100),
                    ],
                    None,
                ),
                full(NOW + 3_100),
                ("a", NOW + 100),
            ),
        ] {
            let pool = Pool::new(vec![("a", a), ("b", b)]);
            let cands = pool.cands();
            let model = Some("claude-opus-5-5");
            assert_eq!(
                pick(&cands, &Rules::default(), model, NOW, &[]),
                None,
                "{why}"
            );
            let (index, at) = soonest_free(&cands, model, NOW).expect(why);
            assert_eq!((cands[index].id.as_str(), at), expected, "{why}");
            let shown = crate::usage::pool(&cands, model, NOW).all_out_until;
            assert_eq!(
                shown,
                Some(at),
                "{why}: the limit message shows the same time"
            );
        }
        let pool = Pool::new(vec![("a", full(NOW + 100)), ("b", full(NOW + 3_100))]);
        let mut cands = pool.cands();
        cands[0].cordon = true;
        assert_eq!(
            soonest_free(&cands, None, NOW).map(|(index, _)| index),
            Some(1)
        );
        assert_eq!(
            crate::usage::pool(&cands, None, NOW).all_out_until,
            Some(NOW + 3_100),
            "the limit message leaves the cordoned account out too"
        );
        cands[1].ends_at = Some(NOW);
        assert_eq!(
            soonest_free(&cands, None, NOW),
            None,
            "never a closed account"
        );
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
        let unused = read_at(usage(&[("five_hour", 0.0, 0), week], None), NOW - 5);
        assert_eq!(short_window(&unused, NOW), ShortWindow::Idle);
        let weekly_only = read_at(usage(&[week], None), NOW - 5);
        assert_eq!(short_window(&weekly_only, NOW), ShortWindow::Unknown);
    }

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
        let access = access(cands, None, NOW);
        prime_with_access(
            cands,
            &access,
            &order(cands, &Rules::default(), None, NOW),
            None,
            NOW,
            &recent,
        )
        .map(|index| cands[index].id.to_string())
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
        pool.usages[1]
            .windows
            .insert("seven_day".to_owned(), Window::new(0.9, NOW + 6 * DAY));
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

    #[test]
    fn remote_access_keeps_lacks_even_when_no_account_has_the_model() {
        let mut small = Usage::default();
        small.models.known = Some([("small-model".to_owned(), "Small".to_owned())].into());
        let pool = Pool::new(vec![("a", small.clone()), ("b", small)]);
        let cands = pool.cands();
        assert_eq!(
            remote_access(&cands, Some("big-model"), NOW),
            vec![Access::Lacks, Access::Lacks]
        );
        assert_eq!(
            remote_access(&cands, Some("small-model"), NOW),
            vec![Access::Has, Access::Has]
        );
        assert_eq!(
            remote_access(&cands, None, NOW),
            vec![Access::Has, Access::Has]
        );
    }

    #[test]
    fn select_eligible_never_falls_back_and_respects_exclusions() {
        let full = usage(&[("five_hour", 1.0, NOW + 3600)], None);
        let pool = Pool::new(vec![("a", full.clone()), ("b", full)]);
        let cands = pool.cands();
        let acc = remote_access(&cands, None, NOW);
        let sel = select_eligible(&cands, &acc, &Rules::default(), None, NOW, &[], None, None);
        assert_eq!(sel.next, None);

        let open = Pool::new(vec![("a", Usage::default()), ("b", Usage::default())]);
        let cands = open.cands();
        let acc = remote_access(&cands, None, NOW);
        let pref = Preference {
            account: AccountId::new("a"),
            expires_at: None,
        };
        let sel = select_eligible(
            &cands,
            &acc,
            &Rules::default(),
            None,
            NOW,
            &[AccountId::new("a")],
            Some(&pref),
            None,
        );
        assert_eq!(sel.next, Some((1, NextReason::Rank)));
    }
}
