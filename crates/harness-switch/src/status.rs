//! The JSON shape is documented in the README (`status --json`). Add fields freely; renaming or removing one is a
//! breaking change and bumps [`JSON_VERSION`].

use serde::Serialize;

use crate::adapter::Adapter;
use crate::clock;
use crate::config::{Account, CliSetup};
use crate::launch;
use crate::rank::{self, NextReason};
use crate::sessions::Sessions;
use crate::store::Store;
use crate::usage::{self, Quota, Usage};

pub const JSON_VERSION: u32 = 1;

#[derive(Debug, Serialize)]
pub struct Report {
    pub cli: &'static str,
    pub binary: String,
    pub strategy: &'static str,
    pub sticky_seconds: i64,
    pub new_session_max_used_percent: f64,
    #[serde(skip)]
    pub needs_week_room: bool,
    pub storm_starts_per_minute: u32,
    pub prime_idle_windows: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preference: Option<PreferenceReport>,
    pub next: Option<Next>,
    /// Per kind of window, over the accounts that new work can go to.
    pub total_left: Vec<TotalLeft>,
    pub accounts: Vec<AccountReport>,
}

#[derive(Debug, Serialize)]
pub struct TotalLeft {
    pub window: String,
    pub left_percent: f64,
    /// 100 for each account.
    pub of_percent: u32,
    pub accounts: u32,
}

#[derive(Debug, Serialize)]
pub struct Next {
    pub account: String,
    pub reason: NextReason,
}

#[derive(Debug, Serialize)]
pub struct PreferenceReport {
    pub account: String,
    pub expires_at: Option<String>,
    pub effective: bool,
    pub skipped_reason: Option<&'static str>,
}

#[derive(Debug, Serialize)]
pub struct AccountReport {
    pub account: String,
    pub rank: Option<usize>,
    pub headroom_percent: Option<f64>,
    pub windows: Vec<WindowReport>,
    pub deadline: Option<String>,
    pub blocked_until: Option<String>,
    /// `blocked_until` for Antigravity's Claude and GPT models, which have limits of their own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_until_3p: Option<String>,
    pub disabled_since: Option<String>,
    /// When its CLI was first seen without a sign-in that works: no new or resumed session runs here meanwhile.
    pub signed_out_since: Option<String>,
    /// Taken out of rotation with `account disable`: no new or resumed session runs here.
    pub disabled: bool,
    /// Sessions seen here within `sticky_seconds` plus active remote runs.
    pub sessions: u32,
    /// Active remote runs currently assigned to this account.
    pub active_runs: u32,
    pub options: Options,
    pub home: String,
    pub priming: Priming,
    /// The models that another account has and this one does not, also one out of rotation. Nothing while its CLI has not
    /// listed its own.
    pub missing_models: Option<Vec<String>>,
    /// The models that the account refused, whatever its CLI lists.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub refused_models: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct WindowReport {
    pub name: String,
    pub used_percent: f64,
    /// Nothing while nothing has used the window.
    pub resets_at: Option<String>,
    pub rolled_over: bool,
}

#[derive(Debug, Serialize)]
pub struct Options {
    pub priority: i64,
    pub cordon: bool,
    pub ends_at: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Priming {
    pub short_window: rank::ShortWindow,
    pub primed_at: Option<String>,
}

fn percent(fraction: f64) -> f64 {
    (fraction.clamp(0.0, 1.0) * 1000.0).round() / 10.0
}

fn windows(usage: &Usage, now: i64) -> Vec<WindowReport> {
    usage
        .windows
        .iter()
        .map(|(name, window)| WindowReport {
            name: name.clone(),
            used_percent: percent(window.used),
            resets_at: (!window.is_unused()).then(|| clock::rfc3339(window.resets_at)),
            rolled_over: !window.is_unused() && window.resets_at <= now,
        })
        .collect()
}

fn total_left(quota: Quota, cands: &[rank::Candidate<'_>], now: i64) -> Vec<TotalLeft> {
    usage::left(cands, now)
        .into_iter()
        .map(|(window, left)| TotalLeft {
            window: quota.recorded_as(&window),
            left_percent: (left.share * 1000.0).round() / 10.0,
            of_percent: left.accounts * 100,
            accounts: left.accounts,
        })
        .collect()
}

fn options(account: &Account) -> Options {
    Options {
        priority: account.priority,
        cordon: account.cordon,
        ends_at: account.ends_at.map(clock::rfc3339),
    }
}

pub fn report(
    adapter: &Adapter,
    setup: &CliSetup,
    store: &Store,
    sessions: &Sessions,
    now: i64,
) -> Report {
    let active = sessions.active(now, setup.sticky_seconds);
    let active_runs = sessions.active_runs(now);
    let preference = store.preference();
    let usages = if preference.is_some() {
        launch::usages(setup, store, &sessions.pending_until(now), None)
    } else {
        store.load_all(&setup.accounts, Quota::Main)
    };
    let primes = sessions.primes(now);
    let recent_starts = sessions.recent_starts(now);
    let cands = launch::candidates(setup, &usages, &recent_starts);
    let third_party = store.load_all(&setup.accounts, Quota::ThirdParty);
    let third_party = launch::candidates(setup, &third_party, &recent_starts);
    let rank::Selection {
        order,
        next,
        skipped,
    } = rank::select(
        &cands,
        &setup.rules,
        None,
        now,
        preference.as_ref(),
        Some(&primes),
    );
    let next = next.filter(|&(_, reason)| preference.is_some() || reason != NextReason::Fallback);
    let missing = rank::missing_models(&cands);
    let recorded: Vec<_> = setup.accounts.iter().map(|it| store.load(&it.id)).collect();
    let until = |at: Option<i64>| at.filter(|&until| until > now).map(clock::rfc3339);
    let accounts = setup
        .accounts
        .iter()
        .zip(&usages)
        .enumerate()
        .map(|(index, (account, (id, usage)))| AccountReport {
            account: id.to_string(),
            rank: order
                .iter()
                .position(|&ranked| ranked == index)
                .map(|place| place + 1),
            headroom_percent: rank::headroom(usage, None, now).map(percent),
            windows: windows(&recorded[index], now),
            deadline: rank::deadline(usage, None, account.ends_at, now).map(clock::rfc3339),
            blocked_until: until(usage.blocked_until),
            blocked_until_3p: until(recorded[index].blocked_until_3p),
            disabled_since: usage.disabled_at.map(clock::rfc3339),
            signed_out_since: usage.signed_out_at.map(clock::rfc3339),
            disabled: usage.disabled_by_user,
            sessions: active.get(id).copied().unwrap_or(0),
            active_runs: active_runs.get(id).copied().unwrap_or(0),
            options: options(account),
            home: account.home.display().to_string(),
            priming: Priming {
                short_window: rank::short_window(usage, now),
                primed_at: primes.accounts.get(id).copied().map(clock::rfc3339),
            },
            missing_models: missing[index]
                .as_ref()
                .map(|ids| ids.iter().map(|&id| id.to_owned()).collect()),
            refused_models: usage.models.refused.keys().cloned().collect(),
        })
        .collect();
    Report {
        cli: adapter.name,
        binary: setup.binary.display().to_string(),
        strategy: setup.rules.strategy.name(),
        sticky_seconds: setup.sticky_seconds,
        new_session_max_used_percent: percent(setup.rules.new_session_max_used),
        needs_week_room: setup.rules.needs_week_room,
        storm_starts_per_minute: setup.rules.storm_starts_per_minute,
        prime_idle_windows: setup.rules.prime_idle_windows,
        preference: preference.map(|pref| PreferenceReport {
            account: pref.account.to_string(),
            expires_at: pref.expires_at.map(clock::rfc3339),
            effective: skipped.is_none(),
            skipped_reason: skipped,
        }),
        next: next.map(|(index, reason)| Next {
            account: setup.accounts[index].id.to_string(),
            reason,
        }),
        total_left: [(Quota::Main, &cands), (Quota::ThirdParty, &third_party)]
            .into_iter()
            .flat_map(|(quota, cands)| total_left(quota, cands, now))
            .collect(),
        accounts,
    }
}

pub fn json(reports: &[Report]) -> String {
    #[derive(Serialize)]
    struct Document<'a> {
        version: u32,
        clis: &'a [Report],
    }
    let document = Document {
        version: JSON_VERSION,
        clis: reports,
    };
    serde_json::to_string_pretty(&document).unwrap_or_default() + "\n"
}

fn or_dash(text: Option<&str>) -> String {
    text.unwrap_or("-").to_owned()
}

fn windows_text(windows: &[WindowReport]) -> String {
    if windows.is_empty() {
        return "-".to_owned();
    }
    windows
        .iter()
        .map(|window| {
            let reset = match &window.resets_at {
                None => "(unused)".to_owned(),
                Some(at) if window.rolled_over => format!("resets {at} (rolled over)"),
                Some(at) => format!("resets {at}"),
            };
            format!("{} {:.0}% {reset}", window.name, window.used_percent)
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// As in `week: 79% left of 200%, 2 accounts`.
fn total_text(total: &TotalLeft) -> String {
    let (quota, window) = Quota::of_recorded(&total.window);
    let window = match window {
        "five_hour" => "5 hours".to_owned(),
        "seven_day" => "week".to_owned(),
        "thirty_day" => "30 days".to_owned(),
        name => rank::family(name).map_or_else(|| name.to_owned(), |model| format!("{model} week")),
    };
    let accounts = match total.accounts {
        1 => "1 account".to_owned(),
        count => format!("{count} accounts"),
    };
    let quota = match quota {
        Quota::Main => "",
        Quota::ThirdParty => " (3p)",
    };
    format!(
        "{window}{quota}: {:.0}% left of {}%, {accounts}",
        total.left_percent, total.of_percent
    )
}

fn blocked_text(account: &AccountReport) -> String {
    let third_party = account.blocked_until_3p.as_ref();
    let third_party = third_party.map(|until| format!("{until} (3p)"));
    let blocks: Vec<_> = account
        .blocked_until
        .clone()
        .into_iter()
        .chain(third_party)
        .collect();
    or_dash((!blocks.is_empty()).then(|| blocks.join(", ")).as_deref())
}

/// Why starts pass the account over for the models it has, if they do. `listed` says that another account's are known.
fn models_text(account: &AccountReport, listed: bool) -> Option<String> {
    let name = &account.account;
    if account.disabled || account.disabled_since.is_some() || account.signed_out_since.is_some() {
        return None;
    }
    match &account.missing_models {
        None if listed => Some(format!(
            "{name}: its CLI has not listed its models yet, so accounts that are known to have the model come first"
        )),
        Some(missing) if !missing.is_empty() => Some(format!(
            "{name}: its plan lacks {} models that another account has, so while an account in rotation has more, a start that names \
             one of those passes it over and a start that names no model takes it last: {}",
            missing.len(),
            missing.join(", ")
        )),
        _ => None,
    }
}

fn options_text(account: &AccountReport) -> String {
    let options = &account.options;
    let mut parts = Vec::new();
    if account.disabled {
        parts.push("disabled".to_owned());
    }
    if options.priority != 0 {
        parts.push(format!("priority {}", options.priority));
    }
    if options.cordon {
        parts.push("cordoned".to_owned());
    }
    if let Some(end) = &options.ends_at {
        parts.push(format!("ends {end}"));
    }
    if parts.is_empty() {
        "-".to_owned()
    } else {
        parts.join(", ")
    }
}

fn priming_text(priming: &Priming) -> String {
    match &priming.primed_at {
        Some(at) => format!("{} (primed {at})", priming.short_window.name()),
        None => priming.short_window.name().to_owned(),
    }
}

pub fn table(report: &Report) -> String {
    let mut rows = vec![
        [
            "RANK",
            "ACCOUNT",
            "HEADROOM",
            "WINDOWS",
            "DEADLINE",
            "BLOCKED UNTIL",
            "SESSIONS",
            "OPTIONS",
            "SHORT WINDOW",
            "HOME",
            "",
        ]
        .map(str::to_owned),
    ];
    for account in &report.accounts {
        let next = report
            .next
            .as_ref()
            .filter(|next| next.account == account.account);
        rows.push([
            account
                .rank
                .map_or_else(|| "-".to_owned(), |rank| rank.to_string()),
            account.account.clone(),
            match (&account.disabled_since, account.headroom_percent) {
                (Some(_), _) => "provider-disabled".to_owned(),
                (None, _) if account.disabled => "disabled".to_owned(),
                (None, _) if account.signed_out_since.is_some() => "signed out".to_owned(),
                (None, Some(room)) => format!("{room:.0}%"),
                (None, None) => "blocked".to_owned(),
            },
            windows_text(&account.windows),
            or_dash(account.deadline.as_deref()),
            blocked_text(account),
            account.sessions.to_string(),
            options_text(account),
            priming_text(&account.priming),
            account.home.clone(),
            match next {
                Some(next) if next.reason == NextReason::Prime => {
                    "<- next (primes its short window)"
                }
                Some(next) if next.reason == NextReason::Preference => "<- next (preferred)",
                Some(next) if next.reason == NextReason::Fallback => "<- next (no account free)",
                Some(_) => "<- next",
                None => "",
            }
            .to_owned(),
        ]);
    }
    let columns = rows[0].len();
    let widths: Vec<usize> = (0..columns)
        .map(|col| {
            rows.iter()
                .map(|row| row[col].chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut text = format!(
        "{} (binary: {}; strategy: {}; sessions return to their account, active for {}s after their last activity; new sessions avoid {} at {:.0}% or more; {} starts per account per minute; priming idle short windows: {})\n",
        report.cli,
        report.binary,
        report.strategy,
        report.sticky_seconds,
        if report.needs_week_room {
            "short and weekly windows"
        } else {
            "short windows"
        },
        report.new_session_max_used_percent,
        match report.storm_starts_per_minute {
            0 => "no limit on".to_owned(),
            limit => format!("spread after {limit}"),
        },
        if report.prime_idle_windows {
            "on"
        } else {
            "off"
        },
    );
    if let Some(pref) = &report.preference {
        let until = pref.expires_at.as_deref().unwrap_or("cleared");
        let state = pref
            .skipped_reason
            .map_or_else(|| "effective".to_owned(), |why| format!("skipped ({why})"));
        text.push_str(&format!(
            "Preferred account {} until {until}, {state}\n",
            pref.account
        ));
    }
    for total in &report.total_left {
        text.push_str(&total_text(total));
        text.push('\n');
    }
    for row in &rows {
        let cells: Vec<String> = row
            .iter()
            .zip(&widths)
            .map(|(cell, &width)| format!("{cell:<width$}"))
            .collect();
        text.push_str(cells.join("  ").trim_end());
        text.push('\n');
    }
    let accounts = &report.accounts;
    let listed = accounts.iter().any(|it| it.missing_models.is_some());
    for line in accounts.iter().filter_map(|it| models_text(it, listed)) {
        text.push_str(&line);
        text.push('\n');
    }
    for it in accounts.iter().filter(|it| !it.refused_models.is_empty()) {
        text.push_str(&format!(
            "{}: it refused {}, so a start that names one uses the other accounts first\n",
            it.account,
            it.refused_models.join(", ")
        ));
    }
    text
}
