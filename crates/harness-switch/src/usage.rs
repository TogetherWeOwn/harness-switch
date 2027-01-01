//! Usage domain and the on-disk state-file format. Pure: no I/O.
//!
//! One JSON file per account holds a serialized [`Usage`]:
//! `{"windows":{"five_hour":{"used":0.4,"resets_at":1796706000}},"blocked_until":null,"updated_at":1796700000}`.
//! `used` is 0..=1, every window time is in Unix seconds. `observed_at` is absent if the time of the reading is unknown.
//! A window whose CLI reports its length also has `"minutes"`. [`Usage::with_codex_lengths`] adds it to older Codex records.
//! An account its provider disabled has `"disabled_at":<when it was seen>`, which only `harness-switch account restore` clears. An
//! account the user took out of rotation has `"disabled_by_user":true`, which only `harness-switch account enable`
//! clears. No reading or reset clears either. An account whose sign-in is gone has `"signed_out_at":<when it was seen>`,
//! which a reading, a check that finds it signed in and `harness-switch account add` clear. `"doubted_at"` is when a
//! session last failed without saying whether the sign-in is gone. It only limits how often that leads to a check.
//! `"signed_in_at"` is when a finished login or a check last showed a sign-in.
//! `"as_of"` is when the question was asked whose answer is on record for the sign-in and the usage, and `"unsure_since"` when
//! something last happened that only a later question can settle, both in unix microseconds.
//! An account whose plan has ended or whose payment is past due has
//! `"unpaid":{"wait":3600,"until":<unix seconds>}` until a turn on it reports a usage window or a limit's
//! reset time. The windows that limit only Antigravity's Claude and GPT models end in `_3p`, and `"blocked_until_3p"` is
//! their `blocked_until`. `"models":{"known":{"<id>":"<name>"},"ask_again_at":<unix seconds>}` is what the account's CLI last
//! listed as its models. `"unlisted":true` says that it could list none when it was asked after that, and
//! `"refused":{"<id>":<unix seconds>}` when the account last refused a start on a model.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::rank::{self, Candidate};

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

const WEEK_MINUTES: i64 = 7 * 24 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Window {
    pub used: f64,
    /// 0 while nothing has used the window, because its time starts with the first use.
    pub resets_at: i64,
    /// The window's length, from a CLI that reports it. [`rank::kind`] reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minutes: Option<i64>,
    /// The time of this window's reading in Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<i64>,
}

impl Window {
    /// A window whose name says how long it is.
    pub fn new(used: f64, resets_at: i64) -> Self {
        Self {
            used,
            resets_at,
            minutes: None,
            observed_at: None,
        }
    }

    pub fn is_unused(&self) -> bool {
        self.resets_at == 0
    }
}

/// The limits a model counts against. `agy` has the same two windows twice: for the Gemini models, which are its default,
/// and for the Claude and GPT ones, which it calls `3p`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quota {
    Main,
    ThirdParty,
}

const THIRD_PARTY: &str = "_3p";

impl Quota {
    pub const ALL: [Self; 2] = [Self::Main, Self::ThirdParty];

    /// The name its `window`, such as `seven_day`, is recorded under.
    pub fn recorded_as(self, window: &str) -> String {
        match self {
            Self::Main => window.to_owned(),
            Self::ThirdParty => format!("{window}{THIRD_PARTY}"),
        }
    }

    /// The quota that a `recorded` name belongs to, and the name every quota shares.
    pub fn of_recorded(recorded: &str) -> (Self, &str) {
        match recorded.strip_suffix(THIRD_PARTY) {
            Some(window) => (Self::ThirdParty, window),
            None => (Self::Main, recorded),
        }
    }

    /// Its own among the `recorded` windows, under the names every quota shares.
    pub(crate) fn windows(self, recorded: &BTreeMap<String, Window>) -> BTreeMap<String, Window> {
        recorded
            .iter()
            .map(|(name, window)| (Self::of_recorded(name), *window))
            .filter(|((quota, _), _)| *quota == self)
            .map(|((_, name), window)| (name.to_owned(), window))
            .collect()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Usage {
    pub windows: BTreeMap<String, Window>,
    pub blocked_until: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_until_3p: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weekly_blocked_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signed_out_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doubted_at: Option<i64>,
    /// When a finished login or a check last showed that the account has a sign-in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signed_in_at: Option<i64>,
    /// When a check asked for what this says of the sign-in and the usage, in microseconds. What a session or a login tells
    /// counts from when it was recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub as_of: Option<i64>,
    /// When a session last failed without saying why or a login was given up, in microseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unsure_since: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unpaid: Option<Unpaid>,
    #[serde(skip_serializing_if = "Models::never_asked")]
    pub models: Models,
    /// 0 when no reading or check has come in since the account was last signed in.
    pub updated_at: i64,
    /// Set by `account disable`, cleared only by `account enable`. No session starts or resumes here meanwhile.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub disabled_by_user: bool,
    /// Set by [`Usage::of`] alone: the account's plan does not have the models of that quota.
    #[serde(skip)]
    pub lacks_model: bool,
}

/// The models an account's plan has, as its CLI lists them.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Models {
    /// Each id with the name the CLI shows for it. `None` until the CLI has listed some.
    pub known: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub codex_rows: Vec<serde_json::Value>,
    /// 0 makes the next start ask, as after a sign-in.
    pub ask_again_at: i64,
    /// The CLI could list none when it was last asked, so the known ones can be from before a change of plan.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unlisted: bool,
    /// When the account last refused each of these models, in lower case. It shows what a missing list cannot, and counts for
    /// more than an older one.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub refused: BTreeMap<String, i64>,
}

/// How long a list counts. A new plan or a new model shows up once it is over.
const LISTED_FOR: i64 = 3600;
/// When a CLI that could not list any is asked again.
const LIST_AGAIN_AFTER: i64 = 600;

/// What `agy` puts behind a model's id. Hosts also name the model without it.
const EFFORTS: [&str; 4] = ["low", "medium", "high", "xhigh"];

impl Models {
    fn never_asked(&self) -> bool {
        self == &Self::default()
    }

    /// Asks again at the next start. The known ones count until then, but no refusal does.
    #[must_use]
    pub fn expired(self) -> Self {
        Self {
            ask_again_at: 0,
            refused: BTreeMap::new(),
            ..self
        }
    }

    /// Notes that the account refused `model`.
    #[must_use]
    pub fn refused(mut self, model: &str, at: i64) -> Self {
        let last = self.refused.entry(model.to_ascii_lowercase()).or_insert(at);
        *last = at.max(*last);
        self
    }

    /// Notes that the account served `model`.
    #[must_use]
    pub fn served(mut self, model: &str) -> Self {
        self.refused.remove(&model.to_ascii_lowercase());
        self
    }

    pub fn refused_at(&self, model: &str) -> Option<i64> {
        self.refused.get(&model.to_ascii_lowercase()).copied()
    }

    /// Puts the `listed` ones in place of the known ones, unless the CLI listed none because it could not tell. A list says
    /// more than an earlier refusal, except of a model that was on the last list too and refused all the same.
    #[must_use]
    pub fn replaced(self, listed: BTreeMap<String, String>, now: i64) -> Self {
        if listed.is_empty() {
            return Self {
                ask_again_at: now + LIST_AGAIN_AFTER,
                unlisted: true,
                ..self
            };
        }
        let mut new = Self {
            known: Some(listed),
            ask_again_at: now + LISTED_FOR,
            ..Self::default()
        };
        let on_both = |model: &str| [&self, &new].map(|it| it.include(model)) == [Some(true); 2];
        let mut refused = self.refused.clone();
        refused.retain(|model, _| on_both(model));
        new.refused = refused;
        new
    }

    /// Whether `model` is one of them, by its id, its name or its id without the effort. `None` while none are known.
    pub fn include(&self, model: &str) -> Option<bool> {
        let model = model.to_ascii_lowercase();
        let is_it = |(id, name): (&String, &String)| {
            let id = id.to_ascii_lowercase();
            let effort = id.strip_prefix(&model).and_then(|it| it.strip_prefix('-'));
            id == model
                || name.eq_ignore_ascii_case(&model)
                || effort.is_some_and(|effort| EFFORTS.contains(&effort))
        };
        Some(self.known.as_ref()?.iter().any(is_it))
    }
}

/// The wait of an account whose plan has ended or whose payment is past due. Nothing says when it is paid for, so after the
/// wait one start tests it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unpaid {
    /// In seconds.
    pub wait: i64,
    pub until: i64,
}

const FIRST_WAIT: i64 = 3600;
/// Also how long an account can stay unused after it is paid for.
const LONGEST_WAIT: i64 = 4 * 3600;
/// How long a start that tests an unpaid account keeps the others away. Claude Code reports usage with its first answer.
pub const TEST_SECONDS: i64 = 120;

impl Unpaid {
    /// The wait after one more failure, twice the last one. A failure during a wait is another session's, not a new test.
    pub fn again(last: Option<Self>, now: i64) -> Self {
        let wait = match last {
            Some(last) if now < last.until => return last,
            Some(last) => (2 * last.wait).min(LONGEST_WAIT),
            None => FIRST_WAIT,
        };
        Self {
            wait,
            until: now + wait,
        }
    }
}

impl Usage {
    /// Fills in the length of the Codex windows in a record from before lengths were kept. Codex reported either 5 hours
    /// and a week, or later one window alone. That one is a week when, at the last reading, it had more time left than
    /// 5 hours; the sixth hour allows for clocks that disagree. The next reading brings the real length.
    #[must_use]
    pub fn with_codex_lengths(mut self) -> Self {
        let alone = !self.windows.contains_key("secondary");
        for (name, window) in &mut self.windows {
            let left = window.resets_at - self.updated_at;
            window.minutes = window.minutes.or(match name.as_str() {
                "secondary" => Some(WEEK_MINUTES),
                "primary" if alone && left > 6 * 3600 => Some(WEEK_MINUTES),
                "primary" => Some(5 * 60),
                _ => None,
            });
        }
        self
    }

    /// What of this limits a model that counts against `quota`: that quota's windows, under the names every quota shares, and
    /// its block. An account with limits but none of these has a plan without such models.
    #[must_use]
    pub fn of(&self, quota: Quota) -> Self {
        let windows = quota.windows(&self.windows);
        Self {
            lacks_model: windows.is_empty() && !self.windows.is_empty(),
            windows,
            blocked_until: match quota {
                Quota::Main => self.blocked_until,
                Quota::ThirdParty => self.blocked_until_3p,
            },
            blocked_until_3p: None,
            ..self.clone()
        }
    }

    /// Disabled by its provider or by the user: nothing starts or resumes here, and it is no part of the pool.
    pub fn disabled(&self) -> bool {
        self.disabled_at.is_some() || self.disabled_by_user
    }

    /// Nothing has shown yet that the account ever had a sign-in, as after `account add` when its login was not finished.
    /// Only a CLI that is signed in reports usage or a limit.
    pub fn never_signed_in(&self) -> bool {
        self.signed_in_at.is_none()
            && self.windows.is_empty()
            && self.blocked_until.is_none()
            && self.blocked_until_3p.is_none()
    }

    /// A session failed without saying whether the sign-in is gone, and no reading or check has come in since.
    pub fn in_doubt(&self) -> bool {
        self.doubted_at.is_some() && self.updated_at == 0
    }

    /// The account after a sign-in, which can have put another one behind its home.
    #[must_use]
    pub(crate) fn signed_in(self, now: i64) -> Self {
        Self {
            signed_out_at: None,
            doubted_at: None,
            signed_in_at: Some(now),
            models: self.models.expired(),
            updated_at: 0,
            ..self
        }
    }

    /// Dates news that shows a sign-in. Where the account stays signed out, the news did not count.
    #[must_use]
    pub(crate) fn dated(self, as_of: i64) -> Self {
        match self.signed_out_at {
            Some(_) => self,
            None => Self {
                as_of: Some(as_of),
                ..self
            },
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageUpdate {
    pub windows: BTreeMap<String, Window>,
    pub blocked_until: Option<i64>,
}

impl UsageUpdate {
    #[must_use]
    pub(crate) fn observed(mut self, at: i64) -> Self {
        for window in self.windows.values_mut() {
            window.observed_at.get_or_insert(at);
        }
        self
    }

    /// Claude Code reports a window, and when a limit resets, only for an account that is paid for. A 429 that can pass
    /// has neither.
    pub(crate) fn shows_paid(&self) -> bool {
        !self.windows.is_empty() || self.blocked_until.is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OpenWeek(Window);

impl OpenWeek {
    pub(crate) fn new(used: f64, resets_at: i64) -> Option<Self> {
        (0.0..1.0)
            .contains(&used)
            .then_some(Self(Window::new(used, resets_at)))
    }

    #[must_use]
    pub(crate) fn observed(mut self, at: i64) -> Self {
        self.0.observed_at.get_or_insert(at);
        self
    }
}

impl Usage {
    /// Older files can already show zero use while the matching block still holds.
    pub(crate) fn weekly_block(&self, now: i64) -> Option<i64> {
        let until = self.blocked_until?;
        (until > now
            && self.windows.get("seven_day")?.resets_at == until
            && !self.disabled()
            && self.signed_out_at.is_none()
            && self.unpaid.is_none()
            && self.updated_at > 0
            && !self.windows.iter().any(|(name, w)| {
                name != "seven_day" && rank::family(name).is_none() && w.resets_at == until
            }))
        .then_some(until)
    }

    pub(crate) fn keeps_block(&self, now: i64) -> bool {
        self.blocked_until.is_some_and(|until| until > now)
            && self.unpaid.is_none_or(|unpaid| unpaid.until > now)
    }

    pub(crate) fn update_unblocked_windows(&mut self, update: UsageUpdate, now: i64) {
        if self.disabled()
            || self.signed_out_at.is_some()
            || self.unpaid.is_some()
            || self.updated_at == 0
            || self.updated_at > now
        {
            return;
        }
        let weekly = self.weekly_block(now).is_some();
        for (name, window) in update.windows {
            let account_window = rank::family(&name).is_none();
            if window.resets_at <= now
                || (account_window && Some(window.resets_at) == self.blocked_until)
            {
                continue;
            }
            if self.windows.get(&name).is_some_and(|old| {
                (account_window && Some(old.resets_at) == self.blocked_until)
                    || (old.used >= 1.0
                        && old.resets_at > now
                        && (window.used < 1.0 || window.resets_at <= old.resets_at))
            }) {
                continue;
            }
            if weekly {
                self.weekly_blocked_at.get_or_insert(self.updated_at);
            }
            self.windows.insert(name, window);
            self.updated_at = now;
        }
    }

    pub(crate) fn recover_week(&mut self, week: OpenWeek, started: i64, now: i64) -> bool {
        let Some(until) = self.weekly_block(now) else {
            return false;
        };
        let reset = week.0.resets_at;
        let blocked_at = self.weekly_blocked_at.unwrap_or(self.updated_at);
        if blocked_at <= 0
            || blocked_at >= started
            || blocked_at > self.updated_at
            || self.updated_at > now
            || started > now
            || reset < until
            || reset > now + WEEK_MINUTES * 60
        {
            return false;
        }
        self.windows.insert("seven_day".into(), week.0);
        self.blocked_until = None;
        self.weekly_blocked_at = None;
        self.updated_at = now;
        true
    }
}

/// The reset of the recorded week when `update` proves that the week was another account's, as from before another sign-in.
/// A week keeps its reset while it runs, so one account cannot report two.
fn wrong_week(
    recorded: &BTreeMap<String, Window>,
    update: &BTreeMap<String, Window>,
    now: i64,
) -> Option<i64> {
    let old = recorded.get("seven_day")?.resets_at;
    let new = update.get("seven_day")?.resets_at;
    (old > now && old.abs_diff(new) > SAME_RESET as u64).then_some(old)
}

pub fn apply(usage: Usage, update: UsageUpdate, now: i64) -> Usage {
    let unpaid = usage.unpaid.filter(|_| !update.shows_paid());
    let mut windows = usage.windows;
    // An event need not name a model's week, so one it leaves out stays. One that ends with a wrong week is as wrong.
    if let Some(week) = wrong_week(&windows, &update.windows, now) {
        windows.retain(|name, old| {
            rank::family(name).is_none() || (old.resets_at - week).abs() > SAME_RESET
        });
    }
    // Codex may report a window under another name than before, as when a plan loses its 5-hour window.
    windows.retain(|name, old| {
        let kind = rank::kind(name, old.minutes);
        !update
            .windows
            .iter()
            .any(|(name, new)| rank::kind(name, new.minutes) == kind)
    });
    windows.extend(update.windows);
    let blocked_until = update.blocked_until.or_else(|| {
        usage
            .blocked_until
            .filter(|&until| until > now && usage.unpaid == unpaid)
    });
    Usage {
        windows,
        blocked_until,
        weekly_blocked_at: None,
        // Only a CLI that is signed in reports usage or a limit.
        signed_out_at: None,
        unpaid,
        updated_at: now,
        ..usage
    }
}

/// Codex's readings of one window give resets up to 13 seconds apart. Two windows reset hours apart.
const SAME_RESET: i64 = 600;

/// Whether a block until `until` waited for a window that is not in `windows`, all the account has. With an hour or less to
/// go it can also be the guess of [`block_end`], which is no window's reset.
fn waited_for_a_gone_window(until: i64, windows: &BTreeMap<String, Window>, now: i64) -> bool {
    until - now > UNKNOWN_RESET_WAIT
        && windows
            .values()
            .all(|window| (window.resets_at - until).abs() > SAME_RESET)
}

/// Puts `full`, every window the account has, in place of the recorded ones.
pub fn replace(usage: Usage, full: UsageUpdate, confirmed_usable: bool, now: i64) -> Usage {
    let block = usage.blocked_until.filter(|&until| {
        let over = confirmed_usable && waited_for_a_gone_window(until, &full.windows, now);
        until > now && !over
    });
    let block_3p = usage.blocked_until_3p.filter(|&until| until > now);
    let spent_3p = full_until(&Quota::ThirdParty.windows(&full.windows), now);
    Usage {
        blocked_until: full.blocked_until.or(block),
        blocked_until_3p: spent_3p.or(block_3p),
        windows: full.windows,
        // As in [`apply`].
        signed_out_at: None,
        updated_at: now,
        ..usage
    }
}

const UNKNOWN_RESET_WAIT: i64 = 3600;

/// The latest reset among the windows that are full.
fn full_until(windows: &BTreeMap<String, Window>, now: i64) -> Option<i64> {
    windows
        .values()
        .filter(|window| window.used >= 1.0 && window.resets_at > now)
        .map(|window| window.resets_at)
        .max()
}

/// When a limit lifts: the reset time the CLI reported, else the latest reset among windows that are full,
/// else a short wait, so a limit never blocks an account for ever. That guess does not shorten the `block` on record.
pub fn block_end(
    windows: &BTreeMap<String, Window>,
    reported: Option<i64>,
    block: Option<i64>,
    now: i64,
) -> i64 {
    let guess = now + UNKNOWN_RESET_WAIT;
    reported
        .or_else(|| full_until(windows, now))
        .unwrap_or_else(|| block.map_or(guess, |until| until.max(guess)))
}

/// The most a window shows while an account can still take the work it limits. Apps stop at 100, also when they round.
const NOT_FULL: f64 = 0.99;

/// Every account of one CLI that new work can go to, taken together. A disabled, signed-out, cordoned or ended account
/// neither adds usage nor keeps the pool from being out.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Pool {
    /// Per [`rank::kind`] of window: the mean use over the accounts that report it or have a [`stand_in`] for it, and its
    /// soonest reset still ahead. A share that an account cannot use counts as used ([`rank::spent_until`]). A window is full
    /// only when no account can take the work it limits, and then its reset is when the first one can again.
    pub windows: BTreeMap<String, Window>,
    /// When no account can take `model`'s work: when the first one can again, as [`crate::rank::free_at`] says.
    pub all_out_until: Option<i64>,
}

/// The usage of the accounts that new work can go to, also while they are out.
fn open<'a>(cands: &[Candidate<'a>], now: i64) -> Vec<&'a Usage> {
    cands
        .iter()
        .filter(|cand| rank::takes_new_sessions(cand, now) && cand.usage.signed_out_at.is_none())
        .map(|cand| cand.usage)
        .collect()
}

/// What an account with a week counts as in a `kind` of window that it does not have: full while it has no room, else unused
/// in the 5 hours and as its week in the 30 days, whose line shows no week. So a window that only spent accounts have does not
/// read as full beside it. Without a week it is a free plan or not fully read, and a missing model's week can be unread too.
fn stand_in(usage: &Usage, kind: &str, now: i64) -> Option<Window> {
    let own = |wanted| {
        let mut windows = usage.windows.iter();
        windows.find(|(name, window)| rank::kind(name, window.minutes) == wanted)
    };
    let (_, week) = own("seven_day")?;
    let with_room = match kind {
        "five_hour" => Window::new(0.0, 0),
        "thirty_day" => *week,
        _ => return None,
    };
    if own(kind).is_some() {
        return None;
    }
    let out_until = rank::free_at(usage, Some(rank::OTHER_MODEL), now);
    Some(out_until.map_or(with_room, |until| Window::new(1.0, until)))
}

pub fn pool(cands: &[Candidate<'_>], model: Option<&str>, now: i64) -> Pool {
    let open = open(cands, now);
    let out_until = |model: Option<&str>| {
        open.iter()
            .map(|usage| rank::free_at(usage, model, now))
            .collect::<Option<Vec<_>>>()
            .and_then(|until| until.into_iter().min())
    };
    let mut seen = BTreeMap::<&str, Vec<Window>>::new();
    // A CLI's line has only the windows of its own account, so a full pool shows in the shortest one of every account.
    let mut shortest = BTreeSet::new();
    for usage in &open {
        for (name, window) in &usage.windows {
            let kind = rank::kind(name, window.minutes);
            let spent = rank::spent_until(usage, kind, now);
            seen.entry(kind)
                .or_default()
                .push(spent.map_or(*window, |until| Window::new(1.0, until)));
            if rank::is_shortest(usage, kind) {
                shortest.insert(kind);
            }
        }
    }
    for (kind, windows) in &mut seen {
        windows.extend(open.iter().filter_map(|usage| stand_in(usage, kind, now)));
    }
    let others_out = out_until(Some(rank::OTHER_MODEL)).is_some();
    let windows = seen
        .into_iter()
        .filter_map(|(kind, windows)| {
            let ahead: Vec<_> = windows.iter().filter(|w| w.resets_at > now).collect();
            let used = ahead.iter().map(|w| w.used).sum::<f64>() / windows.len() as f64;
            let soonest = |used_only: bool| {
                ahead
                    .iter()
                    .filter(|w| !used_only || w.used > 0.0)
                    .map(|w| w.resets_at)
                    .min()
            };
            // A model's own week shows that only this model has no account left.
            let shows_full = match rank::family(kind) {
                Some(_) => !others_out,
                None => shortest.contains(kind),
            };
            let shown = match out_until(Some(rank::limited_model(kind))) {
                Some(until) if used >= 1.0 || shows_full => Window::new(1.0, until),
                _ => {
                    let resets_at = soonest(true).or_else(|| soonest(false))?;
                    Window::new(used.min(NOT_FULL), resets_at)
                }
            };
            Some((kind.to_owned(), shown))
        })
        .collect();
    Pool {
        windows,
        all_out_until: out_until(model),
    }
}

/// What the accounts of a [`Pool`] have left in one kind of window, added up.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Left {
    /// 1.0 for each account with an unused window.
    pub share: f64,
    /// The accounts that report the window.
    pub accounts: u32,
}

/// Per [`rank::kind`] of window. What an account cannot use counts as gone: all it has left in a window shorter than a
/// full one, and in its shortest window while it is blocked.
pub fn left(cands: &[Candidate<'_>], now: i64) -> BTreeMap<String, Left> {
    let mut total = BTreeMap::<String, Left>::new();
    for usage in open(cands, now) {
        let blocked = usage.blocked_until.is_some_and(|until| until > now);
        for (name, window) in &usage.windows {
            let kind = rank::kind(name, window.minutes);
            let gone = rank::spent_until(usage, kind, now).is_some()
                || blocked && rank::is_shortest(usage, kind);
            let left = total.entry(kind.to_owned()).or_default();
            left.accounts += 1;
            left.share += match window.resets_at > now {
                _ if gone => 0.0,
                true => 1.0 - window.used.clamp(0.0, 1.0),
                false => 1.0,
            };
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_000_000;

    fn id(name: &str) -> AccountId {
        AccountId::new(name)
    }

    fn window(used: f64, resets_at: i64) -> Window {
        Window::new(used, resets_at)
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
    fn an_open_week_cannot_lift_another_block_or_a_limit_from_a_concurrent_turn() {
        let until = NOW + 86400;
        let mut blocked = usage_with(&[("seven_day", window(0.0, until))], Some(until));
        blocked.updated_at = NOW - 10;
        let mut same_time = blocked.clone();
        same_time
            .windows
            .insert("five_hour".into(), window(1.0, until));
        let week = OpenWeek::new(0.31, until + 86400).expect("open week");
        for mut usage in [
            same_time,
            Usage {
                blocked_until: Some(until - 1),
                ..blocked.clone()
            },
            Usage {
                updated_at: NOW,
                ..blocked.clone()
            },
            Usage {
                updated_at: 0,
                ..blocked.clone()
            },
            Usage {
                disabled_at: Some(NOW - 1),
                ..blocked.clone()
            },
            Usage {
                disabled_by_user: true,
                ..blocked.clone()
            },
            Usage {
                signed_out_at: Some(NOW - 1),
                ..blocked.clone()
            },
            Usage {
                unpaid: Some(Unpaid { wait: 3600, until }),
                ..blocked
            },
        ] {
            let before = usage.clone();
            assert!(!usage.recover_week(week, NOW, NOW + 1));
            assert_eq!(usage, before);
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
    fn a_plan_has_a_model_under_its_id_its_name_or_its_id_without_the_effort() {
        let listed = [
            ("gemini-4-neon-low", "Gemini Neon (Low)"),
            ("gpt-6-luna", "gpt-6-luna"),
        ]
        .map(|(id, name)| (id.to_owned(), name.to_owned()));
        let models = Models::default().replaced(listed.into(), NOW);
        for name in ["Gemini-4-Neon-Low", "gemini neon (low)", "gemini-4-neon"] {
            assert_eq!(models.include(name), Some(true), "{name}");
        }
        for name in ["gemini-4-neon-high", "gemini-4", "gpt-6"] {
            assert_eq!(models.include(name), Some(false), "{name}");
        }
        assert_eq!(Models::default().include("gpt-6"), None);
        let asked_offline = models.clone().replaced(BTreeMap::new(), NOW);
        assert_eq!(asked_offline.known, models.known);
    }

    #[test]
    fn a_week_with_another_reset_takes_only_the_model_weeks_that_end_with_the_old_one_along() {
        let recorded = || {
            usage_with(
                &[
                    ("five_hour", window(0.9, NOW + 3_600)),
                    ("seven_day", window(0.99, NOW + 2 * DAY)),
                    ("seven_day_fable", window(0.12, NOW + 2 * DAY)),
                    ("seven_day_opus", window(1.0, NOW + 5 * DAY)),
                ],
                None,
            )
        };
        let kept = |name: &str, resets_at: i64, now: i64| {
            let update = UsageUpdate {
                windows: [(name.to_owned(), window(0.17, resets_at))].into(),
                blocked_until: None,
            };
            let windows = apply(recorded(), update, now).windows;
            let models = windows.into_iter().filter(|(_, old)| old.used != 0.17);
            models.map(|(name, _)| name).collect::<Vec<_>>()
        };
        assert_eq!(
            kept("seven_day", NOW + 5 * DAY, NOW),
            ["five_hour", "seven_day_opus"],
            "a week that still runs cannot get another reset"
        );
        let models = ["five_hour", "seven_day_fable", "seven_day_opus"];
        assert_eq!(kept("seven_day", NOW + 2 * DAY, NOW), models, "same week");
        assert_eq!(
            kept("seven_day", NOW + 9 * DAY, NOW + 2 * DAY),
            models,
            "the next week"
        );
        assert_eq!(
            kept("five_hour", NOW + 7_200, NOW),
            ["seven_day", "seven_day_fable", "seven_day_opus"],
            "a reading that does not name the week"
        );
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

    fn with_cands<T>(usages: &[Usage], of: impl Fn(&[Candidate<'_>]) -> T) -> T {
        let id = id("any");
        let cands: Vec<_> = usages
            .iter()
            .map(|usage| Candidate {
                id: &id,
                usage,
                priority: 0,
                ends_at: None,
                cordon: false,
                recent_starts: 0,
            })
            .collect();
        of(&cands)
    }

    fn pooled(usages: &[Usage]) -> Pool {
        with_cands(usages, |cands| pool(cands, None, NOW))
    }

    #[test]
    fn pool_averages_each_window_over_the_accounts_that_report_it() {
        let pooled = pooled(&[
            usage_with(
                &[
                    ("five_hour", window(0.8, NOW + 300)),
                    ("seven_day", window(0.6, NOW + 9_000)),
                ],
                None,
            ),
            usage_with(
                &[
                    ("five_hour", window(0.0, NOW + 100)),
                    ("seven_day", window(0.9, NOW - 5)),
                ],
                None,
            ),
            Usage::default(),
        ]);
        assert_eq!(pooled.windows["five_hour"], window(0.4, NOW + 300));
        assert_eq!(pooled.windows["seven_day"], window(0.3, NOW + 9_000));
        assert_eq!(pooled.all_out_until, None);
    }

    const HOUR: i64 = 3_600;
    const DAY: i64 = 24 * HOUR;

    #[test]
    fn a_full_week_fills_the_shorter_window_and_the_reset_is_when_an_account_can_work_again() {
        let week_is_full = usage_with(
            &[
                ("five_hour", window(0.0, NOW + HOUR)),
                ("seven_day", window(1.0, NOW + 2 * DAY)),
            ],
            None,
        );
        let with_five_hours = |used| {
            usage_with(
                &[
                    ("five_hour", window(used, NOW + 3 * HOUR)),
                    ("seven_day", window(0.0, NOW + 5 * DAY)),
                ],
                None,
            )
        };
        let full = pooled(&[week_is_full.clone(), with_five_hours(1.0)]).windows;
        assert_eq!(full["five_hour"], window(1.0, NOW + 3 * HOUR));
        assert_eq!(full["seven_day"], window(0.5, NOW + 2 * DAY));
        let both_full = |hours, days| {
            let hours = ("five_hour", window(1.0, NOW + hours * HOUR));
            let days = ("seven_day", window(1.0, NOW + days * DAY));
            pooled(&[usage_with(&[hours, days], None), week_is_full.clone()]).windows
        };
        for windows in [both_full(1, 1), both_full(30, 1)] {
            let until = windows["five_hour"].resets_at;
            assert_eq!(windows["five_hour"].used, 1.0);
            assert_eq!(windows["seven_day"], window(1.0, until));
        }
        let open = pooled(&[week_is_full, with_five_hours(0.4)]).windows;
        assert_eq!(open["five_hour"], window(0.7, NOW + 3 * HOUR));
        assert_eq!(open["seven_day"], window(0.5, NOW + 2 * DAY));
    }

    #[test]
    fn a_lone_account_keeps_its_own_figures_beside_a_full_window() {
        let own = [
            ("five_hour", window(1.0, NOW + HOUR)),
            ("seven_day", window(0.3, NOW + DAY)),
            ("seven_day_opus", window(0.1, NOW + DAY)),
        ];
        let usage = usage_with(&own, None);
        assert_eq!(pooled(std::slice::from_ref(&usage)).windows, usage.windows);
    }

    #[test]
    fn a_thirty_day_window_stays_out_of_the_weekly_average() {
        let week = |used| usage_with(&[("seven_day", window(used, NOW + DAY))], None);
        let free_plan = usage_with(&[("thirty_day", window(0.0, NOW + 20 * DAY))], None);
        let shown = |usages: &[Usage]| pooled(usages).windows["seven_day"].used;
        assert_eq!(shown(&[week(0.25), week(0.99)]), 0.62);
        assert_eq!(shown(&[week(0.25), week(0.99), free_plan.clone()]), 0.62);
        assert_eq!(shown(&[week(0.76), week(0.45), free_plan]), 0.605);
    }

    #[test]
    fn blocked_accounts_in_mixed_codex_windows() {
        let month = usage_with(&[("thirty_day", window(0.2, NOW + 20 * DAY))], None);
        let blocked_week = usage_with(
            &[("seven_day", window(0.3, NOW + 5 * DAY))],
            Some(NOW + HOUR),
        );
        let shown = pooled(&[month.clone(), blocked_week.clone()]).windows;
        assert_eq!(shown["thirty_day"].used, 0.6);
        assert_eq!(shown["seven_day"].used, 0.3);

        let blocked_month = usage_with(
            &[("thirty_day", window(0.2, NOW + 20 * DAY))],
            Some(NOW + 2 * HOUR),
        );
        let shown = pooled(&[blocked_month, blocked_week]).windows;
        assert_eq!(shown["thirty_day"], window(1.0, NOW + HOUR));
        assert_eq!(shown["seven_day"], window(1.0, NOW + HOUR));
    }

    #[test]
    fn an_account_with_a_week_and_no_such_limit_counts_by_the_room_it_has() {
        let hours = |used| ("five_hour", window(used, NOW + HOUR));
        let week = |used, days| ("seven_day", window(used, NOW + days * DAY));
        let month = |used| usage_with(&[("thirty_day", window(used, NOW + 20 * DAY))], None);
        let spent = usage_with(&[hours(0.2), week(1.0, 2)], None);
        let weekly = |used| usage_with(&[week(used, 6)], None);
        let full_hours = usage_with(&[hours(1.0), week(0.3, 5)], None);
        let open = usage_with(&[hours(0.4), week(0.5, 5)], None);
        let blocked = usage_with(&[week(0.1, 6)], Some(NOW + HOUR));
        let unread = Usage::default();
        for (why, usages, kind, percent) in [
            ("it has room", vec![&spent, &weekly(0.1)], "five_hour", 50),
            (
                "it has room beside full hours",
                vec![&spent, &weekly(0.1), &full_hours],
                "five_hour",
                67,
            ),
            ("no room", vec![&spent, &weekly(1.0)], "five_hour", 100),
            ("no reading", vec![&spent, &unread], "five_hour", 99),
            ("both open", vec![&open, &weekly(0.1)], "five_hour", 20),
            (
                "its week is full",
                vec![&open, &weekly(1.0)],
                "five_hour",
                70,
            ),
            ("blocked", vec![&open, &blocked], "five_hour", 70),
            (
                "a free plan is no week",
                vec![&spent, &month(0.0)],
                "five_hour",
                99,
            ),
            (
                "a spent free plan beside a week",
                vec![&month(1.0), &weekly(0.1)],
                "thirty_day",
                55,
            ),
            (
                "a spent free plan beside a week that is nearly full",
                vec![&month(1.0), &weekly(0.98)],
                "thirty_day",
                99,
            ),
        ] {
            let usages: Vec<_> = usages.into_iter().cloned().collect();
            let shown = pooled(&usages).windows[kind].used * 100.0;
            assert_eq!(shown.round() as i64, percent, "{why}");
        }
        let opus = usage_with(&[("seven_day_opus", window(0.4, NOW + DAY))], None);
        let shown = pooled(&[opus, weekly(0.1)]).windows;
        assert_eq!(shown["seven_day_opus"].used, 0.4, "it may have no reading");
    }

    /// Every mix of three accounts in these states, against the ranking that picks the account of a start.
    #[test]
    fn a_window_is_full_exactly_when_no_account_can_take_the_work_it_limits() {
        let states: Vec<Usage> = [
            (vec![], None),
            (vec![], Some(6 * HOUR)),
            (
                vec![("five_hour", 0.2, HOUR), ("seven_day", 0.3, DAY)],
                None,
            ),
            (
                vec![("five_hour", 1.0, HOUR), ("seven_day", 0.3, DAY)],
                None,
            ),
            (
                vec![("five_hour", 0.2, HOUR), ("seven_day", 1.0, DAY)],
                None,
            ),
            (
                vec![("five_hour", 1.0, HOUR), ("seven_day", 1.0, DAY)],
                None,
            ),
            (vec![("five_hour", 0.2, -1), ("seven_day", 1.0, DAY)], None),
            (
                vec![("five_hour", 0.2, HOUR), ("seven_day", 0.97, DAY)],
                Some(2 * HOUR),
            ),
            (vec![("seven_day", 0.996, 2 * DAY)], None),
            (vec![("seven_day", 1.0, 2 * DAY)], None),
            (vec![("five_hour", 0.2, -1)], Some(2 * HOUR)),
            (
                vec![("five_hour", 1.0, HOUR), ("seven_day_opus", 0.1, DAY)],
                None,
            ),
            (vec![("thirty_day", 0.1, 9 * DAY)], None),
            (vec![("thirty_day", 1.0, 9 * DAY)], None),
            (
                vec![
                    ("five_hour", 0.2, HOUR),
                    ("seven_day", 0.3, DAY),
                    ("seven_day_opus", 1.0, DAY),
                ],
                None,
            ),
        ]
        .into_iter()
        .map(|(windows, blocked)| {
            let windows: Vec<_> = windows
                .into_iter()
                .map(|(name, used, left)| (name, window(used, NOW + left)))
                .collect();
            usage_with(&windows, blocked.map(|left| NOW + left))
        })
        .collect();
        let count = states.len();
        for mix in 0..count.pow(3) {
            let usages = [0, 1, 2].map(|place| states[mix / count.pow(place) % count].clone());
            let shown = pooled(&usages).windows;
            let check = |model: &str, line: &mut dyn Iterator<Item = &String>| {
                let free: Option<Vec<_>> = usages
                    .iter()
                    .map(|usage| rank::free_at(usage, Some(model), NOW))
                    .collect();
                let out_until = free.and_then(|free| free.into_iter().min());
                let resets: Vec<_> = line
                    .filter_map(|name| shown.get(name))
                    .filter(|window| (window.used * 100.0).round() >= 100.0)
                    .map(|window| window.resets_at)
                    .collect();
                assert_eq!(
                    !resets.is_empty(),
                    out_until.is_some(),
                    "{model}: {usages:#?}"
                );
                assert!(
                    resets.iter().all(|&at| Some(at) == out_until),
                    "{usages:#?}"
                );
            };
            // A line has only the windows of the account it came from.
            for own in usages.iter().filter(|usage| !usage.windows.is_empty()) {
                let names = own.windows.keys();
                check(
                    "sonnet",
                    &mut names.filter(|name| rank::family(name).is_none()),
                );
            }
            if usages.iter().any(|usage| !usage.windows.is_empty()) {
                check("opus", &mut shown.keys());
            }
        }
    }

    #[test]
    fn what_an_account_cannot_use_is_not_left() {
        let hours = |used, resets_in| ("five_hour", window(used, NOW + resets_in));
        let week = |used| ("seven_day", window(used, NOW + DAY));
        for (why, windows, blocked, expected) in [
            (
                "both open",
                [hours(0.25, HOUR), week(0.5)],
                None,
                [0.75, 0.5],
            ),
            (
                "the week is full",
                [hours(0.25, HOUR), week(1.0)],
                None,
                [0.0; 2],
            ),
            (
                "the hours are full",
                [hours(1.0, HOUR), week(0.5)],
                None,
                [0.0, 0.5],
            ),
            (
                "the hours are over",
                [hours(1.0, -1), week(0.5)],
                None,
                [1.0, 0.5],
            ),
            (
                "blocked",
                [hours(0.25, HOUR), week(0.5)],
                Some(NOW + HOUR),
                [0.0, 0.5],
            ),
        ] {
            let usage = usage_with(&windows, blocked);
            let total = with_cands(&[usage, Usage::default()], |cands| left(cands, NOW));
            let one = |share| Left { share, accounts: 1 };
            assert_eq!(total["five_hour"], one(expected[0]), "{why}");
            assert_eq!(total["seven_day"], one(expected[1]), "{why}");
        }
        let closed = Usage {
            signed_out_at: Some(NOW),
            ..usage_with(&[week(0.0)], None)
        };
        assert_eq!(
            with_cands(&[closed], |cands| left(cands, NOW)),
            BTreeMap::new()
        );
    }

    #[test]
    fn a_codex_record_from_before_lengths_were_kept_gets_them() {
        let (short, week) = (Some(300), Some(10_080));
        for (why, windows, expected) in [
            ("a week alone", vec![("primary", 6 * DAY)], vec![week]),
            ("five hours alone", vec![("primary", 5 * 3600)], vec![short]),
            (
                "with a second one, the first is the short one",
                vec![("primary", 6 * DAY), ("secondary", 3600)],
                vec![short, week],
            ),
            (
                "other CLIs name the length",
                vec![("five_hour", 3600), ("seven_day", 6 * DAY)],
                vec![None, None],
            ),
        ] {
            // Read ten days ago, so every window has rolled over since.
            let read_at = NOW - 10 * DAY;
            let windows: Vec<_> = windows
                .into_iter()
                .map(|(name, left)| (name, window(0.5, read_at + left)))
                .collect();
            let record = Usage {
                updated_at: read_at,
                ..usage_with(&windows, None)
            };
            let filled = record.with_codex_lengths();
            let minutes: Vec<_> = filled.windows.values().map(|w| w.minutes).collect();
            assert_eq!(minutes, expected, "{why}");
        }
        let known = Window {
            minutes: Some(43_200),
            ..window(0.5, NOW + 3600)
        };
        let record = usage_with(&[("primary", known)], None);
        assert_eq!(record.clone().with_codex_lengths(), record);
    }

    #[test]
    fn pool_is_out_only_when_every_account_is_blocked_and_then_shows_the_soonest_unblock() {
        let blocked = |until| usage_with(&[], Some(until));
        let all_out = pooled(&[blocked(NOW + 900), blocked(NOW + 100)]);
        assert_eq!(all_out.all_out_until, Some(NOW + 100));
        let one_free = pooled(&[blocked(NOW + 900), blocked(NOW - 1)]);
        assert_eq!(one_free.all_out_until, None);
        assert_eq!(pooled(&[]), Pool::default());
    }

    #[test]
    fn block_end_prefers_the_reported_time_then_full_windows_then_a_longer_block_then_a_short_wait()
    {
        let windows: BTreeMap<_, _> = [
            ("five_hour".to_owned(), window(1.0, NOW + 100)),
            ("seven_day".to_owned(), window(0.3, NOW + 9_000)),
            ("old".to_owned(), window(1.0, NOW - 5)),
        ]
        .into();
        let long = Some(NOW + 9_000);
        assert_eq!(block_end(&windows, Some(NOW + 7), long, NOW), NOW + 7);
        assert_eq!(block_end(&windows, None, long, NOW), NOW + 100);
        for (block, end) in [(None, 3_600), (Some(NOW + 60), 3_600), (long, 9_000)] {
            assert_eq!(block_end(&BTreeMap::new(), None, block, NOW), NOW + end);
        }
    }

    #[test]
    fn the_state_file_of_an_account_without_marks_names_none() {
        let json = serde_json::to_string(&Usage::default()).expect("serialize");
        assert_eq!(
            json,
            r#"{"windows":{},"blocked_until":null,"updated_at":0}"#
        );
        let older = r#"{"windows":{},"blocked_until":null,"unpaid":null,"updated_at":0}"#;
        assert_eq!(
            serde_json::from_str::<Usage>(older).expect("parse"),
            Usage::default()
        );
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

    #[test]
    fn a_refusal_ends_with_a_new_list_or_a_served_run_but_not_with_a_list_that_said_so_before() {
        let list = |ids: &[&str]| {
            let named = ids.iter().map(|id| ((*id).to_owned(), (*id).to_owned()));
            named.collect::<BTreeMap<_, _>>()
        };
        let refused = Models::default().refused("GPT-6.3-Astra", NOW);
        assert_eq!(refused.refused_at("gpt-6.3-astra"), Some(NOW));
        assert_eq!(refused.refused_at("gpt-6-luna"), None);
        let after = |models: &Models, listed: &[&str]| {
            let models = models.clone().replaced(list(listed), NOW + 9);
            models.refused_at("gpt-6.3-astra")
        };
        assert_eq!(after(&refused, &[]), Some(NOW));
        assert_eq!(after(&refused, &["gpt-6.3-astra"]), None);
        assert_eq!(after(&refused, &["gpt-6-luna"]), None);
        let listed_before = Models::default().replaced(list(&["gpt-6.3-astra"]), NOW);
        let refused_anyway = listed_before.refused("gpt-6.3-astra", NOW);
        assert_eq!(after(&refused_anyway, &["gpt-6.3-astra"]), Some(NOW));
        assert_eq!(after(&refused_anyway, &["gpt-6-luna"]), None);
        for ended in [
            refused.clone().served("gpt-6.3-astra"),
            refused.clone().expired(),
        ] {
            assert_eq!(ended.refused_at("gpt-6.3-astra"), None);
        }
        let old_file: Models =
            serde_json::from_str(r#"{"known":null,"ask_again_at":5}"#).expect("an older file");
        assert_eq!(old_file.ask_again_at, 5);
        assert_eq!(
            serde_json::to_string(&old_file).expect("json"),
            r#"{"known":null,"ask_again_at":5}"#
        );
    }
}
