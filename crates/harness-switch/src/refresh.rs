//! For a CLI whose sessions do not report usage (`Adapter::usage_args`), runs the CLI's own usage command on each
//! account whose record is stale and records what it prints. The CLI does the asking; the wrapper only reads stdout.

use std::ffi::OsString;
use std::thread;
use std::time::Duration;

use crate::adapter::{Adapter, Signal};
use crate::config::{Account, CliSetup};
use crate::store::Store;
use crate::usage::UsageUpdate;
use crate::{clock, observe, proc};

pub const STALE_AFTER: i64 = 600;
const WAIT: Duration = Duration::from_secs(20);

/// Refreshes every account of `setup` that is not disabled and whose usage record is older than [`STALE_AFTER`], in
/// parallel.
pub fn stale(adapter: &Adapter, setup: &CliSetup, store: &Store) {
    if adapter.usage_args.is_none() {
        return;
    }
    let now = clock::now();
    let due: Vec<&Account> = setup
        .accounts
        .iter()
        .filter(|account| {
            let usage = store.load(&account.id);
            usage.disabled_at.is_none() && now - usage.updated_at >= STALE_AFTER
        })
        .collect();
    thread::scope(|scope| {
        for account in due {
            scope.spawn(move || account_now(adapter, setup, store, account));
        }
    });
}

/// Runs the usage command on one account. Returns whether it reported usage. Either way the attempt counts as the
/// account's latest reading, so an account that is signed out or offline is not asked again on every launch.
pub fn account_now(adapter: &Adapter, setup: &CliSetup, store: &Store, account: &Account) -> bool {
    let Some(usage_args) = adapter.usage_args else {
        return false;
    };
    let args: Vec<OsString> = usage_args.iter().map(OsString::from).collect();
    let stdout = match adapter.command(&setup.binary, &account.home, &args) {
        Ok(mut command) => proc::stdout_within(&mut command, WAIT).unwrap_or_default(),
        Err(error) => {
            eprintln!("harness-switch: {error}");
            Vec::new()
        }
    };
    let mut reported = false;
    for line in stdout.split(|&byte| byte == b'\n') {
        let signal = (adapter.classify)(line);
        reported |= matches!(signal, Signal::Usage(_) | Signal::Rejected(_));
        observe::record(store, account, signal);
    }
    if !reported && let Err(error) = store.update(&account.id, UsageUpdate::default(), clock::now())
    {
        eprintln!("harness-switch: cannot record usage: {error}");
    }
    reported
}
