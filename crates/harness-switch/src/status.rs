use crate::adapter::Adapter;
use crate::clock;
use crate::config::{Account, CliSetup};
use crate::launch;
use crate::rank;
use crate::sessions::Sessions;
use crate::store::Store;
use crate::usage::Usage;

fn percent(fraction: f64) -> String {
    format!("{:.0}%", fraction * 100.0)
}

fn windows_text(usage: &Usage, now: i64) -> String {
    if usage.windows.is_empty() {
        return "-".to_owned();
    }
    usage
        .windows
        .iter()
        .map(|(name, window)| {
            let rolled = if window.resets_at <= now {
                " (rolled over)"
            } else {
                ""
            };
            format!(
                "{name} {} resets {}{rolled}",
                percent(window.used.clamp(0.0, 1.0)),
                clock::rfc3339(window.resets_at)
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn options_text(account: &Account) -> String {
    let mut options = Vec::new();
    if account.priority != 0 {
        options.push(format!("priority {}", account.priority));
    }
    if account.cordon {
        options.push("cordoned".to_owned());
    }
    if let Some(end) = account.ends_at {
        options.push(format!("ends {}", clock::rfc3339(end)));
    }
    if options.is_empty() {
        "-".to_owned()
    } else {
        options.join(", ")
    }
}

/// A table of every account with its usage, its place in the ranking, the sessions bound to it, and which one a
/// new session would start on. Reads local state files only, and removes expired session bindings and start markers.
pub fn render(
    adapter: &Adapter,
    setup: &CliSetup,
    store: &Store,
    sessions: &Sessions,
    now: i64,
) -> String {
    let usages = store.load_all(&setup.accounts);
    let census = sessions.census(now, setup.sticky_seconds);
    let cands = launch::candidates(setup, &usages, &census);
    let order = rank::order(&cands, &setup.rules, None, now);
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
            "HOME",
            "",
        ]
        .map(str::to_owned),
    ];
    for (index, (account, (id, usage))) in setup.accounts.iter().zip(&usages).enumerate() {
        let place = order.iter().position(|&ranked| ranked == index);
        rows.push([
            place.map_or_else(|| "-".to_owned(), |place| (place + 1).to_string()),
            id.to_string(),
            rank::headroom(usage, None, now).map_or_else(|| "blocked".to_owned(), percent),
            windows_text(usage, now),
            rank::deadline(usage, None, account.ends_at, now)
                .map_or_else(|| "-".to_owned(), clock::rfc3339),
            usage
                .blocked_until
                .filter(|&until| until > now)
                .map_or_else(|| "-".to_owned(), clock::rfc3339),
            census.get(id).map_or(0, |count| count.bound).to_string(),
            options_text(account),
            account.home.display().to_string(),
            if place == Some(0) { "<- next" } else { "" }.to_owned(),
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
        "{} (binary: {}; strategy: {}; sessions stay {}s; new sessions avoid short windows at {} or more; {} starts per account per minute)\n",
        adapter.name,
        setup.binary.display(),
        setup.rules.strategy.name(),
        setup.sticky_seconds,
        percent(setup.rules.new_session_max_used),
        match setup.rules.storm_starts_per_minute {
            0 => "no limit on".to_owned(),
            limit => format!("spread after {limit}"),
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
