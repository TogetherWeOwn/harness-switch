use crate::adapter::Adapter;
use crate::clock;
use crate::config::CliSetup;
use crate::store::Store;
use crate::usage::{self, Usage};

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

/// A table of every account with its usage, and which one a new session would start on. Reads local state files only.
pub fn render(adapter: &Adapter, setup: &CliSetup, store: &Store, now: i64) -> String {
    let usages = store.load_all(&setup.accounts);
    let next = usage::pick(&usages, now, &[]);
    let mut rows = vec![[
        "ACCOUNT".to_owned(),
        "HEADROOM".to_owned(),
        "WINDOWS".to_owned(),
        "BLOCKED UNTIL".to_owned(),
        "HOME".to_owned(),
        String::new(),
    ]];
    for (account, (id, usage)) in setup.accounts.iter().zip(&usages) {
        rows.push([
            id.to_string(),
            usage::headroom(usage, now).map_or_else(|| "blocked".to_owned(), percent),
            windows_text(usage, now),
            usage
                .blocked_until
                .filter(|&until| until > now)
                .map_or_else(|| "-".to_owned(), clock::rfc3339),
            account.home.display().to_string(),
            if next.as_ref() == Some(id) {
                "<- next"
            } else {
                ""
            }
            .to_owned(),
        ]);
    }
    let widths: Vec<usize> = (0..6)
        .map(|col| {
            rows.iter()
                .map(|row| row[col].chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut text = format!("{} (binary: {})\n", adapter.name, setup.binary.display());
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
