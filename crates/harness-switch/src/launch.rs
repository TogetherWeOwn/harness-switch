use std::ffi::OsString;
use std::process::Command;

use crate::adapter::Adapter;
use crate::clock;
use crate::config::{Account, CliSetup};
use crate::store::Store;
use crate::{observe, supervise};
use crate::usage;

/// The account to start on: most headroom, or the one that unblocks first when all are blocked.
fn choose<'a>(setup: &'a CliSetup, store: &Store, now: i64) -> &'a Account {
    let usages = store.load_all(&setup.accounts);
    let picked = usage::pick(&usages, now, &[]);
    if picked.is_none() {
        store.log(now, "no-account-left");
    }
    let id = picked.or_else(|| usage::soonest_unblocked(&usages));
    let account = id
        .as_ref()
        .and_then(|id| setup.accounts.iter().find(|account| &account.id == id))
        .unwrap_or(&setup.accounts[0]);
    let room = usages
        .iter()
        .find(|(id, _)| id == &account.id)
        .and_then(|(_, usage)| usage::headroom(usage, now));
    if let Some(room) = room {
        store.log(
            now,
            &format!("pick account={} headroom={room:.2}", account.id),
        );
    }
    account
}

/// Starts the real CLI on the chosen account and returns the exit code to use.
pub fn launch(
    adapter: &'static Adapter,
    setup: &CliSetup,
    store: &Store,
    args: Vec<OsString>,
) -> i32 {
    let account = choose(setup, store, clock::now());
    if (adapter.supervise)(&args) {
        return match &adapter.switching {
            Some(switching) => supervise::run(adapter, switching, setup, store, args, account),
            None => observe::run(adapter, setup, store, &args, account),
        };
    }
    passthrough(adapter, setup, account, &args)
}

fn passthrough(adapter: &Adapter, setup: &CliSetup, account: &Account, args: &[OsString]) -> i32 {
    let mut command = Command::new(&setup.binary);
    command.args(args).env(adapter.home_env, &account.home);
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
