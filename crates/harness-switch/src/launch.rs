use std::collections::BTreeMap;
use std::ffi::OsString;
use std::process::Command;

use crate::adapter::{self, Adapter};
use crate::clock;
use crate::config::{Account, CliSetup};
use crate::rank::{self, Candidate};
use crate::sessions::{Census, Sessions};
use crate::store::Store;
use crate::usage::{self, AccountId, Usage};
use crate::{observe, supervise};

/// The ranking's view of every account: its usage, options and recent starts.
pub fn candidates<'a>(
    setup: &'a CliSetup,
    usages: &'a [(AccountId, Usage)],
    census: &BTreeMap<AccountId, Census>,
) -> Vec<Candidate<'a>> {
    setup
        .accounts
        .iter()
        .zip(usages)
        .map(|(account, (id, usage))| Candidate {
            id,
            usage,
            priority: account.priority,
            ends_at: account.ends_at,
            cordon: account.cordon,
            recent_starts: census.get(id).map_or(0, |count| count.recent_starts),
        })
        .collect()
}

fn when(time: Option<i64>) -> String {
    time.map_or_else(|| "-".to_owned(), clock::rfc3339)
}

/// One account's numbers for a log line.
fn facts(
    setup: &CliSetup,
    usages: &[(AccountId, Usage)],
    id: &AccountId,
    model: Option<&str>,
    now: i64,
) -> String {
    let Some(index) = setup.accounts.iter().position(|account| &account.id == id) else {
        return String::new();
    };
    let usage = &usages[index].1;
    let room = rank::headroom(usage, model, now)
        .map_or_else(|| "blocked".to_owned(), |room| format!("{room:.2}"));
    let due = rank::deadline(usage, model, setup.accounts[index].ends_at, now);
    format!("headroom={room} deadline={}", when(due))
}

/// The account to start on. A session that ran within `sticky_seconds` stays on its account while that account can
/// still serve it, so its prompt cache is reused. Anything else gets the ranking's best account, or the one that
/// unblocks first when all are blocked.
fn choose<'a>(
    setup: &'a CliSetup,
    store: &Store,
    sessions: &Sessions,
    session: Option<&str>,
    model: Option<&str>,
    now: i64,
) -> &'a Account {
    let usages = store.load_all(&setup.accounts);
    let census = sessions.census(now, setup.sticky_seconds);
    let cands = candidates(setup, &usages, &census);
    let best = rank::pick(&cands, &setup.rules, model, now, &[]).cloned();
    let label = session.unwrap_or("-");

    let binding = session.and_then(|session| sessions.get(session));
    let reason = match &binding {
        None => "new",
        Some(binding) if now - binding.seen_at >= setup.sticky_seconds => "cache-cold",
        Some(binding) => match setup.accounts.iter().position(|a| a.id == binding.account) {
            None => "account-gone",
            Some(index) if !rank::can_continue(&usages[index].1, model, now) => "account-spent",
            Some(index) => {
                let account = &setup.accounts[index];
                let other = best
                    .as_ref()
                    .filter(|best| *best != &account.id)
                    .map_or_else(String::new, |best| {
                        format!(
                            " best-new={best} best-new-{}",
                            facts(setup, &usages, best, model, now)
                        )
                    });
                store.log(
                    now,
                    &format!(
                        "stay account={} session={label} idle={}s {}{other}",
                        account.id,
                        now - binding.seen_at,
                        facts(setup, &usages, &account.id, model, now),
                    ),
                );
                record(sessions, session, &account.id, now);
                return account;
            }
        },
    };

    if best.is_none() {
        store.log(now, "no-account-left");
    }
    // With every open account blocked, wait on the one that unblocks first, never on a cordoned or ended one.
    let open: Vec<_> = cands
        .iter()
        .filter(|cand| rank::takes_new_sessions(cand, now))
        .map(|cand| (cand.id.clone(), cand.usage.clone()))
        .collect();
    let id = best
        .or_else(|| usage::soonest_unblocked(&open))
        .or_else(|| usage::soonest_unblocked(&usages));
    let account = id
        .as_ref()
        .and_then(|id| setup.accounts.iter().find(|account| &account.id == id))
        .unwrap_or(&setup.accounts[0]);
    store.log(
        now,
        &format!(
            "pick account={} reason={reason} strategy={} session={label} {}",
            account.id,
            setup.rules.strategy.name(),
            facts(setup, &usages, &account.id, model, now),
        ),
    );
    record(sessions, session, &account.id, now);
    account
}

/// Counts the start for storm control and binds the session, when it has an id, to the account.
fn record(sessions: &Sessions, session: Option<&str>, account: &AccountId, now: i64) {
    if let Err(error) = sessions.started(account, now) {
        eprintln!("harness-switch: cannot record the session start: {error}");
    }
    if let Some(session) = session
        && let Err(error) = sessions.bind(session, account, now)
    {
        eprintln!("harness-switch: cannot record the session: {error}");
    }
}

/// Starts the real CLI on the chosen account and returns the exit code to use.
pub fn launch(
    adapter: &'static Adapter,
    setup: &CliSetup,
    store: &Store,
    sessions: &Sessions,
    args: Vec<OsString>,
) -> i32 {
    let session = adapter
        .switching
        .as_ref()
        .and_then(|switching| (switching.session_id_arg)(&args));
    let model = adapter::model_arg(&args);
    let account = choose(
        setup,
        store,
        sessions,
        session.as_deref(),
        model.as_deref(),
        clock::now(),
    );
    if (adapter.supervise)(&args) {
        return match &adapter.switching {
            Some(switching) => {
                supervise::run(adapter, switching, setup, store, sessions, args, account)
            }
            None => observe::run(adapter, setup, store, &args, account),
        };
    }
    passthrough(adapter, setup, account, &args)
}

fn passthrough(adapter: &Adapter, setup: &CliSetup, account: &Account, args: &[OsString]) -> i32 {
    let mut command = Command::new(&setup.binary);
    adapter.on_account(command.args(args), &account.home);
    run_in_place(&mut command, setup)
}

/// Unix replaces this process, so bytes, signals and exit code are the CLI's own.
#[cfg(unix)]
fn run_in_place(command: &mut Command, setup: &CliSetup) -> i32 {
    use std::os::unix::process::CommandExt;
    let error = command.exec();
    eprintln!(
        "harness-switch: cannot start {}: {error}",
        setup.binary.display()
    );
    127
}

/// Windows cannot replace a process, so the CLI runs as a child that shares our stdio and console.
#[cfg(not(unix))]
fn run_in_place(command: &mut Command, setup: &CliSetup) -> i32 {
    match command.status() {
        Ok(status) => crate::proc::exit_code(status),
        Err(error) => {
            eprintln!(
                "harness-switch: cannot start {}: {error}",
                setup.binary.display()
            );
            127
        }
    }
}
