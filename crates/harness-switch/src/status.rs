//! What `harness-switch status` shows, as one report that renders as a table or as JSON.
//!
//! The JSON shape is documented in the README (`status --json`). Add fields freely; renaming or removing one is a
//! breaking change and bumps [`JSON_VERSION`].

use serde::Serialize;

use crate::adapter::Adapter;
use crate::clock;
use crate::config::{Account, CliSetup};
use crate::launch;
use crate::rank;
use crate::sessions::Sessions;
use crate::store::Store;
use crate::usage::Usage;

pub const JSON_VERSION: u32 = 1;

#[derive(Debug, Serialize)]
pub struct Report {
    pub cli: &'static str,
    pub binary: String,
    pub strategy: &'static str,
    pub sticky_seconds: i64,
    pub new_session_max_used_percent: f64,
    pub storm_starts_per_minute: u32,
    pub prime_idle_windows: bool,
    /// The account the next new session starts on, and why: `rank` or `prime`.
    pub next: Option<Next>,
    pub accounts: Vec<AccountReport>,
}

#[derive(Debug, Serialize)]
pub struct Next {
    pub account: String,
    pub reason: &'static str,
}

#[derive(Debug, Serialize)]
pub struct AccountReport {
    pub account: String,
    /// 1 is best. `None` when the account takes no new sessions.
    pub rank: Option<usize>,
    /// `None` while blocked.
    pub headroom_percent: Option<f64>,
    pub windows: Vec<WindowReport>,
    pub deadline: Option<String>,
    pub blocked_until: Option<String>,
    pub sessions: u32,
    pub options: Options,
    pub home: String,
    pub priming: Priming,
}

#[derive(Debug, Serialize)]
pub struct WindowReport {
    pub name: String,
    pub used_percent: f64,
    pub resets_at: String,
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
    /// `running`, `idle` or `unknown`, from the CLI's own readings.
    pub short_window: &'static str,
    /// The clock minute of this account's last priming pick, within the last hour.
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
            resets_at: clock::rfc3339(window.resets_at),
            rolled_over: window.resets_at <= now,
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

/// Every account with its usage, its place in the ranking, the sessions bound to it, and which one a new session
/// would start on. Reads local state files only, and removes expired session bindings, start markers and priming
/// claims.
pub fn report(
    adapter: &Adapter,
    setup: &CliSetup,
    store: &Store,
    sessions: &Sessions,
    now: i64,
) -> Report {
    let usages = store.load_all(&setup.accounts);
    let census = sessions.census(now, setup.sticky_seconds);
    let primes = sessions.primes(now);
    let cands = launch::candidates(setup, &usages, &census);
    let order = rank::order(&cands, &setup.rules, None, now);
    let primes_here = adapter.switching.is_some();
    let prime = primes_here
        .then(|| launch::prime_candidate(setup, &cands, &primes, None, now))
        .flatten();
    let next = match prime {
        Some(index) => Some((index, "prime")),
        None => order.first().map(|&index| (index, "rank")),
    };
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
            windows: windows(usage, now),
            deadline: rank::deadline(usage, None, account.ends_at, now).map(clock::rfc3339),
            blocked_until: usage
                .blocked_until
                .filter(|&until| until > now)
                .map(clock::rfc3339),
            sessions: census.get(id).map_or(0, |count| count.bound),
            options: options(account),
            home: account.home.display().to_string(),
            priming: Priming {
                short_window: rank::short_window(usage, now).name(),
                primed_at: primes.accounts.get(id).copied().map(clock::rfc3339),
            },
        })
        .collect();
    Report {
        cli: adapter.name,
        binary: setup.binary.display().to_string(),
        strategy: setup.rules.strategy.name(),
        sticky_seconds: setup.sticky_seconds,
        new_session_max_used_percent: percent(setup.rules.new_session_max_used),
        storm_starts_per_minute: setup.rules.storm_starts_per_minute,
        prime_idle_windows: primes_here && setup.rules.prime_idle_windows,
        next: next.map(|(index, reason)| Next {
            account: setup.accounts[index].id.to_string(),
            reason,
        }),
        accounts,
    }
}

/// `{"version":1,"clis":[...]}`, one entry per CLI.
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
            format!(
                "{} {:.0}% resets {}{}",
                window.name,
                window.used_percent,
                window.resets_at,
                if window.rolled_over {
                    " (rolled over)"
                } else {
                    ""
                }
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn options_text(options: &Options) -> String {
    let mut parts = Vec::new();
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
        Some(at) => format!("{} (primed {at})", priming.short_window),
        None => priming.short_window.to_owned(),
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
            account
                .headroom_percent
                .map_or_else(|| "blocked".to_owned(), |room| format!("{room:.0}%")),
            windows_text(&account.windows),
            or_dash(account.deadline.as_deref()),
            or_dash(account.blocked_until.as_deref()),
            account.sessions.to_string(),
            options_text(&account.options),
            priming_text(&account.priming),
            account.home.clone(),
            match next {
                Some(next) if next.reason == "prime" => "<- next (primes its short window)",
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
        "{} (binary: {}; strategy: {}; sessions stay {}s; new sessions avoid short windows at {:.0}% or more; {} starts per account per minute; priming idle short windows: {})\n",
        report.cli,
        report.binary,
        report.strategy,
        report.sticky_seconds,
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
    for row in &rows {
        let cells: Vec<String> = row
            .iter()
            .zip(&widths)
            .map(|(cell, &width)| format!("{cell:<width$}"))
            .collect();
        text.push_str(cells.join("  ").trim_end());
        text.push('\n');
    }
    text
}
