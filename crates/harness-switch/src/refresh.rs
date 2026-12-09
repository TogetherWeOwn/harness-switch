//! For a CLI whose sessions do not report usage (`Adapter::usage_args`), runs the CLI's own usage command on each
//! account whose record is stale and records what it prints. The CLI does the asking; the wrapper only reads stdout.

use std::ffi::OsString;
use std::process::Stdio;
use std::thread;
use std::time::{Duration, Instant};

use crate::adapter::Adapter;
use crate::config::{Account, CliSetup};
use crate::store::Store;
use crate::{clock, observe, proc};

/// A record younger than this is fresh enough to rank on.
pub const STALE_AFTER: i64 = 600;
const WAIT: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(50);

/// Refreshes every account of `setup` whose usage record is older than [`STALE_AFTER`], in parallel.
pub fn stale(adapter: &Adapter, setup: &CliSetup, store: &Store) {
    if adapter.usage_args.is_none() {
        return;
    }
    let now = clock::now();
    let due: Vec<&Account> = setup
        .accounts
        .iter()
        .filter(|account| now - store.load(&account.id).updated_at >= STALE_AFTER)
        .collect();
    thread::scope(|scope| {
        for account in due {
            scope.spawn(move || account_now(adapter, setup, store, account));
        }
    });
}

/// Runs the usage command on one account. Returns whether it reported usage.
pub fn account_now(adapter: &Adapter, setup: &CliSetup, store: &Store, account: &Account) -> bool {
    let Some(usage_args) = adapter.usage_args else {
        return false;
    };
    let args: Vec<OsString> = usage_args.iter().map(OsString::from).collect();
    let before = store.load(&account.id).updated_at;
    let mut command = match adapter.command(&setup.binary, &account.home, &args) {
        Ok(command) => command,
        Err(error) => {
            eprintln!("harness-switch: {error}");
            return false;
        }
    };
    let spawned = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = spawned else {
        return false;
    };
    let deadline = Instant::now() + WAIT;
    while matches!(child.try_wait(), Ok(None)) {
        if Instant::now() >= deadline {
            proc::terminate(&mut child);
            return false;
        }
        thread::sleep(POLL);
    }
    let Ok(output) = child.wait_with_output() else {
        return false;
    };
    for line in output.stdout.split(|&byte| byte == b'\n') {
        observe::record(store, account, (adapter.classify)(line));
    }
    store.load(&account.id).updated_at != before
}
