//! Runs a CLI that cannot switch accounts mid-session. Its stdout is copied to the host line for line
//! while each line is classified, so the next launch knows the account's usage and its limits. A usage
//! line shows the pool across accounts; every other byte is the CLI's own. The session it names is bound to the
//! account, again when the run ends, so the next start of that session comes back to it. One that lives on another
//! account is bound only once a line shows that this one serves it.
//! Stderr, signals and the exit code are the CLI's own. So is stdin, unless the host's prompts come there:
//! then its bytes are copied unchanged, and the first prompt makes the start count. So does a turn that the CLI starts by
//! itself, as Codex does for a goal.

use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Write};
use std::process::{ChildStdin, Stdio};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::thread;

use serde_json::value::RawValue;

use crate::adapter::{Adapter, IsPrompt, Signal};
use crate::clock;
use crate::config::{Account, CliSetup};
use crate::launch::Picked;
use crate::proc::{self, SignalForwarder, StandIn, StdioConfig};
use crate::sessions::{Sessions, Start};
use crate::store::{Store, WeekSource};
use crate::usage::{self, AccountId, Quota, Usage, UsageUpdate};
use crate::{claude, refresh};

fn update_for(signal: Signal, current: &Usage, now: i64) -> Option<UsageUpdate> {
    let (mut update, reported) = match signal {
        Signal::Usage(update) | Signal::ClaudeWeek(_, update) => return Some(update),
        Signal::FullUsage {
            mut update,
            limited,
            ..
        } => {
            let main = Quota::Main.windows(&update.windows);
            update.blocked_until =
                limited.then(|| usage::block_end(&main, update.blocked_until, now));
            return Some(update);
        }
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
    // A guessed end would pass for a reported one and end the unpaid state.
    if current.unpaid.is_some() && reported.is_none() && !update.shows_paid() {
        return Some(update);
    }
    let mut windows = current.windows.clone();
    windows.extend(update.windows.clone());
    update.blocked_until = Some(usage::block_end(&windows, reported, now));
    Some(update)
}

/// Records what `signal` says of `account`. A limit that names no window holds back the models that count against `quota`.
pub fn record(store: &Store, account: &Account, signal: Signal, quota: Quota) {
    let now = clock::now();
    match signal {
        Signal::Disabled { .. } => return disable(store, account, now),
        Signal::SignedOut { .. } => return sign_out(store, account, now),
        Signal::Unauthenticated => return doubt(store, account, now),
        Signal::BillingSuspended { .. } => return unpaid(store, account, now),
        Signal::ModelRefused { model } => return refuse_model(store, account, &model, now),
        _ => {}
    }
    let full = match &signal {
        Signal::FullUsage {
            confirmed_usable, ..
        } => Some(*confirmed_usable),
        _ => None,
    };
    let current = store.load(&account.id).of(quota);
    let Some(update) = update_for(signal, &current, now) else {
        return;
    };
    if let Some(until) = update.blocked_until {
        log_limit(store, account, until, quota, now);
    }
    let recorded = match (full, quota, update.blocked_until) {
        (Some(confirmed_usable), ..) => store.replace(&account.id, update, confirmed_usable, now),
        (None, Quota::ThirdParty, Some(until)) => store.block_3p(&account.id, until, now),
        (None, ..) => store.update(&account.id, update, now),
    };
    if let Err(error) = recorded {
        eprintln!("harness-switch: cannot record usage: {error}");
    }
}

fn log_limit(store: &Store, account: &Account, until: i64, quota: Quota, now: i64) {
    let of = match quota {
        Quota::Main => "",
        Quota::ThirdParty => " limits=3p",
    };
    store.log(
        now,
        &format!("limit account={} blocked-until={until}{of}", account.id),
    );
}

/// Records what a check of `account` told in one write: whether its sign-in `works` and a `full` reading. Neither counts
/// when something newer was recorded after it `asked`. Returns whether it recorded a reading.
pub fn check(
    store: &Store,
    account: &Account,
    asked: &Usage,
    works: bool,
    full: Option<Signal>,
    reports_usage: bool,
) -> bool {
    let now = clock::now();
    let usable = matches!(
        full,
        Some(Signal::FullUsage {
            confirmed_usable: true,
            ..
        })
    );
    let full = full.and_then(|full| update_for(full, asked, now));
    let told = full.is_some();
    let limit = full.as_ref().and_then(|full| full.blocked_until);
    let recorded = store.answer(&account.id, asked, now, |usage| {
        let is_out = usage.signed_out_at.is_some() || usage.never_signed_in();
        let in_doubt = usage.in_doubt();
        let is_login = works && is_out;
        let mut usage = if is_login {
            usage.signed_in(now)
        } else {
            usage
        };
        if let Some(full) = full {
            return usage::replace(usage, full, usable, now);
        }
        // It told no usage, so the next check waits as after a reading.
        if reports_usage || (!is_login && (is_out || in_doubt)) {
            usage.updated_at = now;
        }
        usage
    });
    let is_recorded = recorded.unwrap_or_else(|error| {
        eprintln!("harness-switch: cannot record the check: {error}");
        false
    });
    if let Some(until) = limit.filter(|_| is_recorded) {
        log_limit(store, account, until, Quota::Main, now);
    }
    told && is_recorded
}

/// A CLI can say it twice of one turn.
pub fn refuse_model(store: &Store, account: &Account, model: &str, at: i64) {
    let last = store.load(&account.id).models.refused_at(model);
    if last.is_some_and(|last| at <= last + 1) {
        return;
    }
    let entry = format!("model-refused account={} model={model}", account.id);
    store.log(clock::now(), &entry);
    if let Err(error) = store.refuse_model(&account.id, model, at) {
        eprintln!("harness-switch: cannot record the refused model: {error}");
    }
}

/// Whether the account refused `model` earlier, so that a run which it serves there is news.
pub fn has_refused(store: &Store, account: &AccountId, model: Option<&str>) -> bool {
    model.is_some_and(|model| store.load(account).models.refused_at(model).is_some())
}

/// The account served a run on `model`, if that was named.
pub fn serve_model(store: &Store, account: &AccountId, model: Option<&str>) {
    if !has_refused(store, account, model) {
        return;
    }
    if let Err(error) = store.serve_model(account, model.unwrap_or_default()) {
        eprintln!("harness-switch: cannot record the served model: {error}");
    }
}

fn unpaid(store: &Store, account: &Account, now: i64) {
    match store.unpaid(&account.id, now) {
        Ok(until) => store.log(
            now,
            &format!("unpaid account={} blocked-until={until}", account.id),
        ),
        Err(error) => eprintln!("harness-switch: cannot record the unpaid account: {error}"),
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
    tell_signed_out(store, account, store.sign_out(&account.id, now), now);
}

/// Records that a check of `account` found no sign-in, unless something newer than when it `asked` shows one.
pub fn no_sign_in(store: &Store, account: &Account, asked: &Usage) {
    let now = clock::now();
    let recorded = store.answer_signed_out(&account.id, asked, now);
    tell_signed_out(store, account, recorded, now);
}

fn tell_signed_out(store: &Store, account: &Account, recorded: io::Result<bool>, now: i64) {
    match recorded {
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

/// For a session that failed for want of a sign-in, of a network or of another provider's key, which its CLI does not tell
/// apart. The next start's
/// check does.
pub fn doubt(store: &Store, account: &Account, now: i64) {
    if let Err(error) = store.doubt(&account.id, now) {
        eprintln!("harness-switch: cannot record the failed sign-in: {error}");
    }
}

/// The events in a stdout line. `claude -p --output-format json` with verbose output prints all of a run's in one array as
/// it ends.
fn events(line: &[u8], only_array: bool) -> Vec<&[u8]> {
    match serde_json::from_slice::<Vec<&RawValue>>(line) {
        Ok(events) => events.iter().map(|event| event.get().as_bytes()).collect(),
        Err(_) if only_array => Vec::new(),
        Err(_) => vec![line],
    }
}

/// Copies the host's lines to the CLI up to the first prompt, and the bytes after it.
fn relay(mut cli: ChildStdin, is_prompt: IsPrompt, start: &Weak<Mutex<Start>>) {
    let mut host = io::stdin().lock();
    let mut line = Vec::new();
    let mut prompted = false;
    while !prompted {
        line.clear();
        if !matches!(host.read_until(b'\n', &mut line), Ok(n) if n > 0) {
            return;
        }
        prompted = is_prompt(&line);
        // It counts before the CLI has it, because a CLI can answer and end at once.
        if prompted && let Some(start) = start.upgrade() {
            let mut start = start.lock().unwrap_or_else(PoisonError::into_inner);
            start.prompted(clock::now());
        }
        if cli.write_all(&line).is_err() {
            return;
        }
    }
    // `io::copy` would splice here on Linux. A splice from a socket keeps the pipe locked while it waits for the host, so
    // the CLI could not read the prompt that is already in it.
    loop {
        let count = match host.fill_buf() {
            Ok(bytes) if !bytes.is_empty() && cli.write_all(bytes).is_ok() => bytes.len(),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            _ => return,
        };
        host.consume(count);
    }
}

/// Starts the CLI on the picked account and returns the exit code to use. The caller can treat this process as
/// the CLI's own.
pub fn run(
    adapter: &Adapter,
    setup: &CliSetup,
    store: &Store,
    sessions: &Sessions,
    args: &[OsString],
    picked: Picked<'_>,
    stand_in: StandIn,
) -> i32 {
    let Picked {
        account,
        start,
        mut home,
        model,
    } = picked;
    let command = match adapter.command(&setup.binary, account, args) {
        Ok(command) => command,
        Err(error) => {
            eprintln!("harness-switch: {error}");
            return 1;
        }
    };
    let prompts = (adapter.prompts)(args);
    let began = clock::now();
    let forwarder = SignalForwarder::start();
    let stdio = StdioConfig {
        stdin: if prompts.is_some() {
            Stdio::piped()
        } else {
            Stdio::inherit()
        },
        stdout: Stdio::piped(),
        stderr: Stdio::inherit(),
    };
    let mut child = match stand_in.spawn(&command, stdio, &forwarder) {
        Ok(child) => child,
        Err(error) => {
            eprintln!(
                "harness-switch: cannot start {}: {error}",
                setup.binary.display()
            );
            return proc::NOT_STARTED;
        }
    };
    let Some(stdout) = child.take_stdout() else {
        child.terminate();
        return 1;
    };
    // Only this function keeps the start, so it ends with the CLI while the thread may still wait for the host.
    let start = Arc::new(Mutex::new(start));
    if let Some((stdin, is_prompt)) = child.take_stdin().zip(prompts) {
        let start = Arc::downgrade(&start);
        thread::spawn(move || relay(stdin, is_prompt, &start));
    }

    let quota = store.quota(model.as_deref());
    let mut was_refused = has_refused(store, &account.id, model.as_deref());
    let settings_decide = (adapter.settings_decide)(args);
    let mut reader = BufReader::new(stdout);
    let mut out = io::stdout().lock();
    let mut line = Vec::new();
    let mut served = false;
    if let Some(home) = &mut home {
        home.ran_on(&account.id, served);
    }
    let mut silent = true;
    loop {
        line.clear();
        if !matches!(reader.read_until(b'\n', &mut line), Ok(n) if n > 0) {
            break;
        }
        silent = false;
        // A lone result is read for nothing else.
        served |= settings_decide && (adapter.served)(&line);
        for event in events(&line, settings_decide) {
            let signal = (adapter.classify)(event);
            if signal == Signal::TurnStart {
                let mut start = start.lock().unwrap_or_else(PoisonError::into_inner);
                start.prompted(clock::now());
            }
            let mut news = false;
            if let Signal::SessionId(named) = &signal {
                if home.as_ref().is_none_or(|home| home.session() != named) {
                    home = Some(sessions.home(named));
                    served = false;
                }
                news = true;
            }
            let away = home.as_ref().is_some_and(|home| home.is_not(&account.id));
            if (was_refused || away && !served) && (adapter.served)(event) {
                served = true;
                news = true;
                was_refused = false;
                serve_model(store, &account.id, model.as_deref());
            }
            if let Some(home) = &mut home {
                if let Signal::ModelRefused { model } = &signal
                    && adapter.last_turn.is_some()
                {
                    home.last_run.model = Some(model.clone());
                }
                if news {
                    home.ran_on(&account.id, served);
                }
            }
            match signal {
                // No turn of this run is older than the run, so only a block from before it can go.
                Signal::ClaudeWeek(week, update) => {
                    let source = WeekSource::Turn(week, update);
                    if let Err(error) = store.record_week(&account.id, began, source) {
                        eprintln!("harness-switch: cannot record usage: {error}");
                    }
                }
                signal => record(store, account, signal, quota),
            }
        }
        let view = || store.view(setup, &account.id, model.as_deref());
        let rewritten = (!settings_decide)
            .then(|| (adapter.rewrite)(&line, &view))
            .flatten();
        let shown = rewritten.as_deref().unwrap_or(&line);
        if out.write_all(shown).and_then(|()| out.flush()).is_err() {
            break;
        }
    }
    // A CLI that still writes finds its stdout closed, as it would without this process between.
    drop(reader);
    let status = child.wait();
    let code = status.as_ref().map_or(1, |&status| proc::exit_code(status));
    // `codex exec` without a sign-in says so on stderr only, which is the host's. Claude Code says it on stdout.
    let signed_out = || store.load(&account.id).signed_out_at.is_some();
    if silent && code == 1 && adapter.name != claude::ADAPTER.name && !signed_out() {
        refresh::account_now(adapter, setup, store, account);
    }
    if let Some(home) = &mut home {
        // The stand-in starts well when the CLI then does not.
        if silent && code == proc::NOT_STARTED {
            home.never_ran();
        } else {
            home.ran_on(&account.id, served);
        }
    }
    // `end_as` may not return, so what this process leaves behind goes first.
    drop(start);
    crate::private::remove_all();
    status.map_or(1, proc::end_as)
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

    #[test]
    fn only_a_reported_window_or_reset_ends_the_unpaid_state() {
        let limit = |resets_at| Signal::LimitReached {
            resets_at,
            session: None,
            request_id: None,
        };
        let full = |used| UsageUpdate {
            windows: [("five_hour".to_owned(), window(used, NOW + 700))].into(),
            blocked_until: None,
        };
        let test_ends = NOW + usage::TEST_SECONDS;
        for (signal, unpaid_after, blocked_until) in [
            (
                Signal::Rejected(UsageUpdate::default()),
                true,
                Some(test_ends),
            ),
            (limit(None), true, Some(test_ends)),
            (limit(Some(NOW + 50)), false, Some(NOW + 50)),
            // Both windows are full, so the later reset counts.
            (Signal::Rejected(full(1.0)), false, Some(NOW + 9_000)),
            (Signal::Usage(full(0.5)), false, None),
        ] {
            let tested = Usage {
                blocked_until: Some(test_ends),
                unpaid: Some(usage::Unpaid {
                    wait: 7_200,
                    until: NOW - 1,
                }),
                ..usage_with(&[("seven_day", window(1.0, NOW + 9_000))])
            };
            let what = format!("{signal:?}");
            let update = update_for(signal, &tested, NOW).expect("an update");
            let after = usage::apply(tested.clone(), update, NOW);
            let expected = tested.unpaid.filter(|_| unpaid_after);
            assert_eq!(
                (after.unpaid, after.blocked_until),
                (expected, blocked_until),
                "{what}"
            );
        }
    }
}
