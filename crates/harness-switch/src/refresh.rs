//! Runs a CLI's own check (`Adapter::check`) on the accounts that need one and records what it says: on all of them for a CLI
//! whose sessions do not report usage, else on those that are signed out, in doubt or never seen signed in. The CLI does the
//! asking; the wrapper only reads its output. The same goes for the models each account has (`Adapter::models`).

use std::ffi::OsString;
use std::thread;
use std::time::Duration;

use crate::adapter::{Adapter, SignIn, Signal};
use crate::config::{Account, CliSetup};
use crate::proc::{self, Output};
use crate::store::Store;
use crate::usage::{Quota, Usage};
use crate::{clock, observe};

pub const STALE_AFTER: i64 = 600;
const WAIT: Duration = Duration::from_secs(20);

/// Whether it takes a check to tell that the account is signed in.
fn unsure(adapter: &Adapter, account: &Account, usage: &Usage) -> bool {
    usage.signed_out_at.is_some()
        || usage.in_doubt()
        || (usage.never_signed_in() && account.is_added(adapter))
}

/// Checks every account of `setup` that needs it, is not disabled and whose latest reading or check is older than
/// [`STALE_AFTER`], and lists the models of those whose list is due, all in parallel.
pub fn stale(adapter: &Adapter, setup: &CliSetup, store: &Store) {
    let now = clock::now();
    thread::scope(|scope| {
        for account in &setup.accounts {
            let usage = store.load(&account.id);
            if usage.disabled() {
                continue;
            }
            let unsure = unsure(adapter, account, &usage);
            // One from later than now is from a clock that was ahead, so nobody knows how old it is.
            let due = !(0..STALE_AFTER).contains(&(now - usage.updated_at));
            if due && (adapter.check.reports_usage || unsure) {
                scope.spawn(move || {
                    account_now(adapter, setup, store, account);
                    // Only now is it known whether the account has a sign-in to list models with.
                    if unsure {
                        due_models(adapter, setup, store, account);
                    }
                });
            }
            if !unsure {
                scope.spawn(move || due_models(adapter, setup, store, account));
            }
        }
    });
}

/// Lists the account's models if that is due. An account alone in its pool gets every start anyway.
fn due_models(adapter: &Adapter, setup: &CliSetup, store: &Store, account: &Account) {
    let Some(list) = &adapter.models else {
        return;
    };
    let before = store.load(&account.id);
    if setup.accounts.len() < 2
        || before.models.ask_again_at > clock::now()
        || unsure(adapter, account, &before)
    {
        return;
    }
    let answered = |output: &Output| (list.listed)(output).is_some();
    let output = ask(adapter, setup, account, list.args, list.stdin, answered);
    // After a login while the CLI answered, the answer can be from before it.
    if store.load(&account.id).signed_in_at != before.signed_in_at {
        return;
    }
    let listed = (list.listed)(&output).unwrap_or_default();
    if let Err(error) = store.record_models(&account.id, listed, clock::now()) {
        eprintln!("harness-switch: cannot record the models: {error}");
    }
}

/// What the CLI prints on this account, or nothing when it cannot start.
fn ask(
    adapter: &Adapter,
    setup: &CliSetup,
    account: &Account,
    args: &[&str],
    stdin: &str,
    answered: impl Fn(&Output) -> bool,
) -> Output {
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    match adapter.command(&setup.binary, account, &args) {
        Ok(command) => proc::ask(&command, stdin, WAIT, answered).unwrap_or_default(),
        Err(error) => {
            eprintln!("harness-switch: {error}");
            Output::default()
        }
    }
}

/// Checks one account. Returns whether the CLI reported usage. Either way the attempt counts as the account's latest
/// reading, so an account that is signed out or offline is not asked again on every launch.
pub fn account_now(adapter: &Adapter, setup: &CliSetup, store: &Store, account: &Account) -> bool {
    let check = &adapter.check;
    let signed_in_at = store.load(&account.id).signed_in_at;
    let answered = |output: &Output| (check.sign_in)(output).is_some();
    let output = ask(adapter, setup, account, check.args, check.stdin, answered);
    let mut reported = false;
    if check.reports_usage {
        for line in output.stdout.split(|&byte| byte == b'\n') {
            let signal = (adapter.classify)(line);
            reported |= matches!(
                signal,
                Signal::Usage(_) | Signal::Rejected(_) | Signal::FullUsage { .. }
            );
            observe::record(store, account, signal, Quota::Main);
        }
    }
    if reported {
        return true;
    }
    let before = store.load(&account.id);
    let was_signed_out = before.signed_out_at.is_some();
    let recorded = match (check.sign_in)(&output) {
        // A login finished while the CLI answered, so the answer can be from before it.
        Some(SignIn::Gone) if before.signed_in_at != signed_in_at => Ok(()),
        Some(SignIn::Gone) => {
            let gone = Signal::SignedOut { session: None };
            observe::record(store, account, gone, Quota::Main);
            Ok(())
        }
        Some(SignIn::Works) if was_signed_out || before.never_signed_in() => {
            store.sign_in(&account.id, clock::now())
        }
        _ if was_signed_out
            || before.in_doubt()
            || before.never_signed_in()
            || check.reports_usage =>
        {
            store.checked(&account.id, clock::now())
        }
        _ => Ok(()),
    };
    if let Err(error) = recorded {
        eprintln!("harness-switch: cannot record the check: {error}");
    }
    false
}
