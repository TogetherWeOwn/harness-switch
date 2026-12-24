//! Runs a CLI's own check (`Adapter::check`) on the accounts that need one and records what it says: on all of them for a CLI
//! whose sessions do not report usage, else on those that are signed out, in doubt or never seen signed in. The CLI does the
//! asking; the wrapper only reads its output. The same goes for the models each account has (`Adapter::models`) and for the
//! last run of the session to resume, when nobody read whether its account refused the model.

use std::ffi::OsString;
use std::thread;
use std::time::Duration;

use crate::adapter::{Adapter, SignIn, Signal};
use crate::config::{Account, CliSetup};
use crate::proc::{self, Output};
use crate::sessions::{Home, LastRun, Unread};
use crate::store::Store;
use crate::usage::{Models, Quota, Usage};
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
/// [`STALE_AFTER`], and lists the models of those whose list is due, all in parallel. Also asks what the last run of the
/// session at `home` left open.
pub fn stale(adapter: &Adapter, setup: &CliSetup, store: &Store, home: Option<&Home>) {
    let now = clock::now();
    thread::scope(|scope| {
        for account in &setup.accounts {
            let usage = store.load(&account.id);
            if usage.disabled() {
                continue;
            }
            let open = home
                .filter(|_| setup.accounts.len() > 1)
                .filter(|home| left_open(home, account, &usage.models));
            if let Some((home, _)) = open.zip(adapter.last_turn.as_ref()) {
                scope.spawn(move || last_turn(adapter, setup, store, account, home));
            } else if open.is_some_and(|home| last_run(home).model.is_some()) {
                // Without a list its CLI would not have known that the account lacks the model, so now it can list them.
                let _ = store.list_again(&account.id);
            }
            let unsure = unsure(adapter, account, &usage);
            let due = now - usage.updated_at >= STALE_AFTER;
            let checks = due && (adapter.check.reports_usage || unsure);
            if checks {
                scope.spawn(move || {
                    account_now(adapter, setup, store, account);
                    // Only now can it be known that the account has no sign-in to list models with.
                    if unsure {
                        due_models(adapter, setup, store, account);
                    }
                });
            }
            if !(checks && unsure) {
                scope.spawn(move || due_models(adapter, setup, store, account));
            }
        }
    });
}

fn last_run(home: &Home) -> LastRun {
    let known = home.known.as_ref();
    known
        .map(|known| known.last_run.clone())
        .unwrap_or_default()
}

/// Whether nobody read the session's last run, which was on this account, and the account's `models` do not say whether it
/// has that run's model.
fn left_open(home: &Home, account: &Account, models: &Models) -> bool {
    let LastRun { model, unread } = last_run(home);
    let listed = models.known.is_some() && !models.unlisted;
    let refused = |model: String| models.refused_at(&model).is_some();
    unread.is_some_and(|unread| unread.account == account.id)
        && (!listed || model.is_some_and(refused))
}

/// Records whether the account refused or served the model of the session's last turn. The CLI has that on file, so no prompt
/// runs for it.
fn last_turn(adapter: &Adapter, setup: &CliSetup, store: &Store, account: &Account, home: &Home) {
    let (Some(asks), LastRun { model, unread }) = (&adapter.last_turn, last_run(home)) else {
        return;
    };
    let answered = |output: &Output| (asks.ended)(output).is_some();
    let stdin = (asks.stdin)(home.session());
    let output = ask(adapter, setup, account, asks.args, &stdin, answered);
    let Some(((began, end), Unread { since, .. })) = (asks.ended)(&output).zip(unread) else {
        return;
    };
    // An earlier turn says nothing of the last run, which can have failed before it began one. A later sign-in can be another
    // account's.
    let signed_in_at = store.load(&account.id).signed_in_at;
    if began < since || signed_in_at.is_some_and(|at| at > began) {
        return;
    }
    match end {
        Signal::ModelRefused { model } => {
            observe::refuse_model(store, account, &model, began);
            let mut home = home.clone();
            home.last_run.model = Some(model);
            home.leave_word();
        }
        Signal::TurnEnd => observe::serve_model(store, &account.id, model.as_deref()),
        _ => {}
    }
}

/// Lists the account's models if that is due and it is not signed out. A check that could not tell is no reason against it:
/// `agy` has no usage to report for some accounts that are signed in. An account alone in its pool gets every start anyway.
fn due_models(adapter: &Adapter, setup: &CliSetup, store: &Store, account: &Account) {
    let Some(list) = &adapter.models else {
        return;
    };
    let before = store.load(&account.id);
    if setup.accounts.len() < 2
        || before.models.ask_again_at > clock::now()
        || before.signed_out_at.is_some()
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
        Ok(command) => {
            let mut command = proc::ends_with_us(command);
            proc::ask(&mut command, stdin, WAIT, answered).unwrap_or_default()
        }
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
