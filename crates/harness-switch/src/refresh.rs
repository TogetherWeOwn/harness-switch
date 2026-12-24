//! Runs a CLI's own check (`Adapter::check`) on the accounts that need one and records what it says: on all of them for a CLI
//! whose sessions do not report usage, else on those that are signed out, in doubt or never seen signed in. The CLI does the
//! asking; the wrapper only reads its output.

use std::ffi::OsString;
use std::thread;
use std::time::Duration;

use crate::adapter::{Adapter, SignIn, Signal};
use crate::config::{Account, CliSetup};
use crate::proc::{self, Output};
use crate::store::Store;
use crate::usage::Quota;
use crate::{clock, observe};

pub const STALE_AFTER: i64 = 600;
const WAIT: Duration = Duration::from_secs(20);

/// Checks every account of `setup` that needs it, is not disabled and whose latest reading or check is older than
/// [`STALE_AFTER`], in parallel.
pub fn stale(adapter: &Adapter, setup: &CliSetup, store: &Store) {
    let now = clock::now();
    let due: Vec<&Account> = setup
        .accounts
        .iter()
        .filter(|account| {
            let usage = store.load(&account.id);
            let unsure = usage.signed_out_at.is_some()
                || usage.in_doubt()
                || (usage.never_signed_in() && account.is_added(adapter));
            (adapter.check.reports_usage || unsure)
                && !usage.disabled()
                && now - usage.updated_at >= STALE_AFTER
        })
        .collect();
    thread::scope(|scope| {
        for account in due {
            scope.spawn(move || account_now(adapter, setup, store, account));
        }
    });
}

/// Checks one account. Returns whether the CLI reported usage. Either way the attempt counts as the account's latest
/// reading, so an account that is signed out or offline is not asked again on every launch.
pub fn account_now(adapter: &Adapter, setup: &CliSetup, store: &Store, account: &Account) -> bool {
    let check = &adapter.check;
    let signed_in_at = store.load(&account.id).signed_in_at;
    let args: Vec<OsString> = check.args.iter().map(OsString::from).collect();
    let answered = |output: &Output| (check.sign_in)(output).is_some();
    let output = match adapter.command(&setup.binary, account, &args) {
        Ok(mut command) => proc::ask(&mut command, check.stdin, WAIT, answered).unwrap_or_default(),
        Err(error) => {
            eprintln!("harness-switch: {error}");
            Output::default()
        }
    };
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
