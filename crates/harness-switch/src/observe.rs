//! Runs a CLI that cannot switch accounts mid-session. Its stdout is copied to the host line for line
//! while each line is classified, so the next launch knows the account's usage and its limits. A usage
//! line shows the pool across accounts; every other byte is the CLI's own. The session it names is bound to the
//! account, again when the run ends, so the next start of that session comes back to it.
//! Stdin, stderr, signals and the exit code are the CLI's own.

use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Write};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;

use crate::adapter::{Adapter, Signal};
use crate::clock;
use crate::config::{Account, CliSetup};
use crate::sessions::Sessions;
use crate::store::Store;
use crate::usage::{self, Usage, UsageUpdate};
use crate::{proc, refresh};

fn update_for(signal: Signal, current: &Usage, now: i64) -> Option<UsageUpdate> {
    let (mut update, reported) = match signal {
        Signal::Usage(update) => return Some(update),
        Signal::Rejected(update) => {
            let reported = update.blocked_until;
            (update, reported)
        }
        Signal::LimitReached { resets_at, .. } => (UsageUpdate::default(), resets_at),
        Signal::ModelLimitReached { name, window, .. } => {
            return Some(UsageUpdate {
                windows: [(name, window)].into(),
                blocked_until: None,
            });
        }
        _ => return None,
    };
    let mut windows = current.windows.clone();
    windows.extend(update.windows.clone());
    update.blocked_until = Some(usage::block_end(&windows, reported, now));
    Some(update)
}

pub fn record(store: &Store, account: &Account, signal: Signal) {
    let now = clock::now();
    match signal {
        Signal::Disabled { .. } => return disable(store, account, now),
        Signal::SignedOut { .. } => return sign_out(store, account, now),
        Signal::Unauthenticated => return doubt(store, account, now),
        _ => {}
    }
    let Some(update) = update_for(signal, &store.load(&account.id), now) else {
        return;
    };
    if let Some(until) = update.blocked_until {
        store.log(
            now,
            &format!("limit account={} blocked-until={until}", account.id),
        );
    }
    if let Err(error) = store.update(&account.id, update, now) {
        eprintln!("harness-switch: cannot record usage: {error}");
    }
}

fn disable(store: &Store, account: &Account, now: i64) {
    store.log(now, &format!("disabled account={}", account.id));
    if let Err(error) = store.disable(&account.id, now) {
        eprintln!("harness-switch: cannot record the disabled account: {error}");
    }
    eprintln!(
        "harness-switch: the provider disabled account {name}, so no start uses it any more; once the provider restores \
         its access, run `harness-switch account restore {cli} {name}`",
        name = account.id,
        cli = store.cli(),
    );
}

fn sign_out(store: &Store, account: &Account, now: i64) {
    match store.sign_out(&account.id, now) {
        Ok(true) => {
            store.log(now, &format!("signed-out account={}", account.id));
            // The host can keep this text, and an account's folder can have a person's name. Only the log names it.
            eprintln!(
                "harness-switch: an account is signed out, so starts use the others until it is signed in again; \
                 `harness-switch status {}` names it",
                store.cli()
            );
        }
        Ok(false) => {}
        Err(error) => eprintln!("harness-switch: cannot record the signed-out account: {error}"),
    }
}

/// A CLI that fails for want of a network does so on every start, and must not be checked before each.
const DOUBT_AFTER: i64 = 60;

/// Has the next start check the account, unless one just did.
pub fn doubt(store: &Store, account: &Account, now: i64) {
    if now - store.load(&account.id).updated_at < DOUBT_AFTER {
        return;
    }
    if let Err(error) = store.expire(&account.id) {
        eprintln!("harness-switch: cannot record the failed sign-in: {error}");
    }
}

/// Starts the CLI on `account` and returns the exit code to use.
pub fn run(
    adapter: &Adapter,
    setup: &CliSetup,
    store: &Store,
    sessions: &Sessions,
    args: &[OsString],
    account: &Account,
) -> i32 {
    let mut command = match adapter.command(&setup.binary, &account.home, args) {
        Ok(command) => command,
        Err(error) => {
            eprintln!("harness-switch: {error}");
            return 1;
        }
    };
    let mut child = match command.stdout(Stdio::piped()).spawn() {
        Ok(child) => child,
        Err(error) => {
            eprintln!(
                "harness-switch: cannot start {}: {error}",
                setup.binary.display()
            );
            return 127;
        }
    };
    let Some(stdout) = child.stdout.take() else {
        proc::terminate(&mut child);
        return 1;
    };
    proc::forward_signals(Arc::new(AtomicU32::new(child.id())));

    let model = crate::adapter::model_arg(args);
    let mut reader = BufReader::new(stdout);
    let mut out = io::stdout().lock();
    let mut line = Vec::new();
    let mut session = None;
    let mut silent = true;
    let mut host_reads = true;
    while host_reads {
        line.clear();
        if !matches!(reader.read_until(b'\n', &mut line), Ok(n) if n > 0) {
            break;
        }
        silent = false;
        let signal = (adapter.classify)(&line);
        if let Signal::SessionId(named) = &signal {
            sessions.bind_or_warn(named, &account.id);
            session = Some(named.clone());
        }
        record(store, account, signal);
        let rewritten =
            (adapter.rewrite)(&line, &|| store.view(setup, &account.id, model.as_deref()));
        let shown = rewritten.as_deref().unwrap_or(&line);
        host_reads = out.write_all(shown).and_then(|()| out.flush()).is_ok();
    }
    let code = if host_reads {
        child.wait().map_or(1, proc::exit_code)
    } else {
        proc::terminate(&mut child);
        1
    };
    // `codex exec` without a sign-in says so on stderr only, which is the host's.
    let signed_out = || store.load(&account.id).signed_out_at.is_some();
    if silent && code == 1 && !signed_out() {
        refresh::account_now(adapter, setup, store, account);
    }
    if let Some(session) = session {
        sessions.bind_or_warn(&session, &account.id);
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::Window;

    const NOW: i64 = 1_000_000;

    fn window(used: f64, resets_at: i64) -> Window {
        Window::new(used, resets_at)
    }

    fn usage_with(windows: &[(&str, Window)]) -> Usage {
        Usage {
            windows: windows
                .iter()
                .map(|(name, w)| ((*name).to_owned(), *w))
                .collect(),
            ..Usage::default()
        }
    }

    #[test]
    fn usage_passes_through_and_other_signals_are_ignored() {
        let update = UsageUpdate {
            windows: [("primary".to_owned(), window(0.5, NOW + 9))].into(),
            blocked_until: None,
        };
        assert_eq!(
            update_for(Signal::Usage(update.clone()), &Usage::default(), NOW),
            Some(update)
        );
        assert_eq!(update_for(Signal::Pass, &Usage::default(), NOW), None);
        assert_eq!(
            update_for(Signal::SessionId("s".into()), &Usage::default(), NOW),
            None
        );
    }

    #[test]
    fn a_limit_with_a_reset_time_blocks_until_then() {
        let update = update_for(
            Signal::LimitReached {
                resets_at: Some(NOW + 50),
                session: None,
                request_id: None,
            },
            &Usage::default(),
            NOW,
        );
        assert_eq!(update.and_then(|u| u.blocked_until), Some(NOW + 50));
    }

    #[test]
    fn a_limit_without_a_reset_time_uses_the_full_window_seen_earlier() {
        let seen = usage_with(&[
            ("primary", window(1.0, NOW + 400)),
            ("secondary", window(0.2, NOW + 9_000)),
        ]);
        let update = update_for(
            Signal::LimitReached {
                resets_at: None,
                session: None,
                request_id: None,
            },
            &seen,
            NOW,
        );
        assert_eq!(update.and_then(|u| u.blocked_until), Some(NOW + 400));
    }

    #[test]
    fn a_rejected_snapshot_blocks_on_its_own_full_window() {
        let rejected = UsageUpdate {
            windows: [("primary".to_owned(), window(1.0, NOW + 700))].into(),
            blocked_until: None,
        };
        let update = update_for(Signal::Rejected(rejected), &Usage::default(), NOW)
            .expect("a rejected snapshot is recorded");
        assert_eq!(update.blocked_until, Some(NOW + 700));
        assert_eq!(update.windows["primary"], window(1.0, NOW + 700));
    }

    #[test]
    fn a_limit_with_nothing_known_waits_a_short_while() {
        let update = update_for(
            Signal::LimitReached {
                resets_at: None,
                session: None,
                request_id: None,
            },
            &Usage::default(),
            NOW,
        );
        assert_eq!(update.and_then(|u| u.blocked_until), Some(NOW + 3600));
    }
}
