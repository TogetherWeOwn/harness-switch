//! Before a start and for `status`, asks Codex and Antigravity for each stale account's usage (`Adapter::check`). A start
//! with just one Codex account skips the check. Claude Code is asked only about accounts that are signed out, in doubt or
//! never seen signed in. The CLI itself also lists each account's models (`Adapter::models`) and says how the session to
//! resume last ran, when nobody read whether its account refused the model.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::thread;
use std::time::Duration;

use crate::adapter::{Adapter, SignIn, Signal};
use crate::config::{Account, CliSetup};
use crate::proc::{self, Output};
use crate::sessions::{Home, LastRun, Unread};
use crate::store::Store;
use crate::usage::{Models, Quota, Usage};
use crate::{clock, codex, launch, observe, rank};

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
                .filter(|home| left_open(adapter, setup, store, home, account, &usage.models));
            if adapter.last_turn.is_none()
                && open.is_some_and(|home| last_run(home).model.is_some())
            {
                // Without a list its CLI would not have known that the account lacks the model, so now it can list them.
                let _ = store.list_again(&account.id);
            }
            // In this order, because a new list can end an earlier refusal.
            let models = move || {
                if let Some(home) = open {
                    last_turn(adapter, setup, store, account, home);
                }
                due_models(adapter, setup, store, account);
            };
            let unsure = unsure(adapter, account, &usage);
            // One from later than now is from a clock that was ahead, so nobody knows how old it is.
            let due = !(0..STALE_AFTER).contains(&(now - usage.updated_at));
            let checks = due && (adapter.check.reports_usage || unsure);
            if checks && unsure {
                scope.spawn(move || {
                    account_now(adapter, setup, store, account);
                    // Only now can it be known that the account has no sign-in to list models with.
                    models();
                });
                continue;
            }
            if checks {
                scope.spawn(move || account_now(adapter, setup, store, account));
            }
            scope.spawn(models);
        }
    });
}

fn last_run(home: &Home) -> LastRun {
    let known = home.known.as_ref();
    known
        .map(|known| known.last_run.clone())
        .unwrap_or_default()
}

/// Whether nobody read the session's last run, which was on this account, and how that went can change where the next one goes.
/// An account can refuse a model that is on its list, so a CLI that keeps the last turn is asked for it with a list too, but
/// not when the session would stay at home either way. A CLI that keeps none can only list its models.
fn left_open(
    adapter: &Adapter,
    setup: &CliSetup,
    store: &Store,
    home: &Home,
    account: &Account,
    models: &Models,
) -> bool {
    let LastRun { model, unread } = last_run(home);
    let model = model.as_deref();
    if unread.is_none_or(|unread| unread.account != account.id) {
        return false;
    }
    let refused = model.is_some_and(|model| models.refused_at(model).is_some());
    refused
        || match adapter.last_turn {
            Some(_) => home.is_not(&account.id) || another_may_have(setup, store, account, model),
            None => models.known.is_none() || models.unlisted,
        }
}

fn another_may_have(
    setup: &CliSetup,
    store: &Store,
    account: &Account,
    model: Option<&str>,
) -> bool {
    let usages = store.load_all(&setup.accounts, store.quota(model));
    let cands = launch::candidates(setup, &usages, &BTreeMap::new());
    let mut others = cands.iter().filter(|cand| *cand.id != account.id);
    others.any(|cand| rank::may_have(cand, model, clock::now()))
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
    let is_earlier = began < since;
    let began = began / 1000;
    let signed_in_at = store.load(&account.id).signed_in_at;
    if is_earlier || signed_in_at.is_some_and(|at| at > began) {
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
    let mut reading = None;
    if adapter.name == codex::ADAPTER.name {
        reading = codex::checked_usage(&output);
    } else if check.reports_usage {
        let mut reported = false;
        for line in output.stdout.split(|&byte| byte == b'\n') {
            let signal = (adapter.classify)(line);
            reported |= matches!(
                signal,
                Signal::Usage(_) | Signal::Rejected(_) | Signal::FullUsage { .. }
            );
            observe::record(store, account, signal, Quota::Main);
        }
        if reported {
            return true;
        }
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
            let now = clock::now();
            let login = store.sign_in(&account.id, now);
            // A login expires the reading, but this check already asked for one.
            if check.reports_usage && reading.is_none() {
                login.and_then(|()| store.checked(&account.id, now))
            } else {
                login
            }
        }
        _ if reading.is_some() => Ok(()),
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
    if let Some(reading) = reading {
        observe::record(store, account, reading, Quota::Main);
        return true;
    }
    false
}
