use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

use crate::adapter::{Adapter, Switching};
use crate::clock;
use crate::config::{self, Account, CliSetup};
use crate::paths::Paths;
use crate::proc::StandIn;
use crate::rank::{self, Candidate, Closed, NextReason};
use crate::sessions::{Home, LastRun, Picking, Sessions, Start, Unread};
use crate::store::Store;
use crate::usage::{AccountId, Quota, Usage};
use crate::{accounts, codex, observe, private, proc, refresh, supervise};

/// How long an interactive run lasts before it counts as one that works, whatever its exit code says then. One that cannot
/// go on, such as for a missing conversation, has ended by now, and closing the terminal ends a good one with an error.
const SETTLED: Duration = Duration::from_secs(60);

/// The usage a pick for `model` goes by. A start that has yet to get a prompt may still test an unpaid account, so that one
/// stays blocked for the others until then.
pub fn usages(
    setup: &CliSetup,
    store: &Store,
    pending_until: &BTreeMap<AccountId, i64>,
    model: Option<&str>,
) -> Vec<(AccountId, Usage)> {
    let mut usages = store.load_all(&setup.accounts, store.quota(model));
    for (id, usage) in &mut usages {
        if usage.unpaid.is_some() {
            let pending = pending_until.get(id).copied();
            usage.blocked_until = usage.blocked_until.max(pending);
        }
    }
    usages
}

/// The ranking's view of every account: its usage, options and recent starts.
pub fn candidates<'a>(
    setup: &'a CliSetup,
    usages: &'a [(AccountId, Usage)],
    recent_starts: &BTreeMap<AccountId, u32>,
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
            recent_starts: recent_starts.get(id).copied().unwrap_or(0),
        })
        .collect()
}

/// `setup` with the accounts and rules that the config has now. A session can run for days, and even the check before a start
/// takes time, so the user can have changed them since. The binary stays the one that runs. No check has asked about an account
/// that is new here, so one that has yet to show a sign-in is left out. Its login can still be open.
fn current<'a>(
    adapter: &Adapter,
    setup: &'a CliSetup,
    store: &Store,
) -> Result<&'a CliSetup, String> {
    let paths = Paths::from_env().map_err(|error| error.to_string())?;
    let config = config::load(&paths.config_file).map_err(|error| error.to_string())?;
    let root = paths.accounts_root(adapter.name);
    let mut now = config::resolve(adapter, config.get(adapter.name), &root)
        .map_err(|error| error.to_string())?;
    now.binary.clone_from(&setup.binary);
    now.rules.needs_week_room = setup.rules.needs_week_room;
    let known = |account: &Account| setup.accounts.iter().any(|it| it.id == account.id);
    now.accounts
        .retain(|account| known(account) || !store.load(&account.id).never_signed_in());
    // The account that a move picks is used until the process ends, so its setup has to last as long. There is one for each
    // change of the config at most.
    Ok(if now == *setup {
        setup
    } else {
        Box::leak(Box::new(now))
    })
}

/// The best account that is not `out` for work that has to go on now. Brings `setup` up to date first. With a config that
/// cannot be read there is none, as for a start.
pub fn next_account<'a>(
    adapter: &Adapter,
    setup: &mut &'a CliSetup,
    store: &Store,
    picking: &Picking<'_>,
    model: Option<&str>,
    out: &[AccountId],
    now: i64,
) -> Option<&'a Account> {
    *setup = current(adapter, setup, store)
        .inspect_err(|error| eprintln!("harness-switch: {error}"))
        .ok()?;
    let setup = *setup;
    let usages = usages(setup, store, &picking.pending_until, model);
    let cands = candidates(setup, &usages, &picking.recent_starts);
    let next = rank::pick(&cands, &setup.rules, model, now, out)?;
    setup.accounts.iter().find(|account| &account.id == next)
}

/// The account for `session`, which a running CLI is about to open: the one that a start with its id would get, with a start
/// there recorded. Brings `setup` up to date first.
pub fn for_session<'a>(
    adapter: &Adapter,
    setup: &mut &'a CliSetup,
    store: &Store,
    sessions: &Sessions,
    session: &str,
    model: Option<&str>,
) -> Option<Picked<'a>> {
    *setup = current(adapter, setup, store)
        .inspect_err(|error| eprintln!("harness-switch: {error}"))
        .ok()?;
    let (session, now) = (Some(session), clock::now());
    choose(setup, store, sessions, session, model, Priming::Off, now)
}

/// The account a CLI starts on, with that start recorded.
pub struct Picked<'a> {
    pub account: &'a Account,
    pub start: Start,
    /// The home of the session the start names.
    pub home: Option<Home>,
    /// The model it runs on, as far as anything says.
    pub model: Option<String>,
}

impl<'a> Picked<'a> {
    /// `primes` says whether the start is to begin the account's idle short window.
    pub fn new(
        picking: &Picking<'_>,
        store: &Store,
        account: &'a Account,
        primes: bool,
        now: i64,
    ) -> Self {
        let start = picking.start(store, &account.id, primes, now);
        Self {
            account,
            start,
            home: None,
            model: None,
        }
    }
}

fn when(time: Option<i64>) -> String {
    time.map_or_else(|| "-".to_owned(), clock::rfc3339)
}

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Priming {
    Off,
    On,
}

/// An earlier conversation never primes: it has an account already, even when its start does not name the session.
fn priming(adapter: &Adapter, args: &[OsString]) -> Priming {
    let supervised = adapter.switching.is_some()
        && (adapter.supervise)(args)
        && !(adapter.settings_decide)(args);
    let continues = adapter
        .switching
        .as_ref()
        .is_some_and(|switching| (switching.continues)(args));
    if supervised && !continues {
        Priming::On
    } else {
        Priming::Off
    }
}

fn choose<'a>(
    setup: &'a CliSetup,
    store: &Store,
    sessions: &Sessions,
    session: Option<&str>,
    model: Option<&str>,
    priming: Priming,
    now: i64,
) -> Option<Picked<'a>> {
    let picking = sessions.pick(now);
    let usages = usages(setup, store, &picking.pending_until, model);
    let cands = candidates(setup, &usages, &picking.recent_starts);
    let label = session.unwrap_or("-");

    // An account that has not listed its models may well have this one, so that is no reason to leave it. One that refused it
    // is left as long as an account that may have it has room.
    let access = rank::access(&cands, model, now);
    let best = || {
        rank::order(&cands, &setup.rules, model, now)
            .first()
            .copied()
    };
    let lacks_model = |index: usize| match access[index] {
        rank::Access::Lacks => true,
        rank::Access::Refused => best().is_some_and(|best| access[best] < access[index]),
        _ => false,
    };
    let home = session.map(|session| sessions.home(session));
    let binding = home.as_ref().and_then(|home| home.known.as_ref());
    let reason = match binding {
        None => "new",
        Some(binding) => match setup.accounts.iter().position(|a| a.id == binding.account) {
            None => "account-gone",
            Some(index) if usages[index].1.disabled() => "account-disabled",
            Some(index) if rank::ended(setup.accounts[index].ends_at, now) => "account-ended",
            Some(index) if usages[index].1.signed_out_at.is_some() => "account-signed-out",
            Some(index) if lacks_model(index) => "account-lacks-model",
            Some(index) if !rank::can_continue(&usages[index].1, model, now) => "account-spent",
            Some(index) => {
                let account = &setup.accounts[index];
                let other = rank::pick(&cands, &setup.rules, model, now, &[])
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
                return Some(Picked {
                    home,
                    ..Picked::new(&picking, store, account, false, now)
                });
            }
        },
    };

    // Priming and a preference are for new sessions. An existing one gets here only when its home cannot serve it.
    let is_new = reason == "new";
    let primes = (is_new && priming == Priming::On).then(|| sessions.primes(now));
    let preference = is_new.then(|| store.preference()).flatten();
    let selection = rank::select(
        &cands,
        &setup.rules,
        model,
        now,
        preference.as_ref(),
        primes.as_ref(),
    );
    let mut next = selection.next;
    // With no account free, a start only makes the CLI show its own limit or sign-in message. That is no reason to move a
    // session, so it starts at home. A new one starts on the account that frees up first.
    if selection.order.is_empty() {
        store.log(now, "no-account-left");
        let at_home = binding
            .filter(|_| ["account-spent", "account-signed-out"].contains(&reason))
            .and_then(|home| cands.iter().position(|cand| cand.id == &home.account))
            .map(|index| (index, NextReason::Fallback));
        next = at_home.or(next);
    }
    let (index, selected_by) = next?;
    let account = &setup.accounts[index];
    let id = &account.id;
    if selected_by == NextReason::Prime {
        let best = cands[selection.order[0]].id;
        store.log(
            now,
            &format!(
                "prime account={id} reason={reason} session={label} short-window=idle instead-of={best} {}",
                facts(setup, &usages, id, model, now),
            ),
        );
        return Some(Picked {
            home,
            ..Picked::new(&picking, store, account, true, now)
        });
    }
    let why = match selected_by {
        NextReason::Preference => " preferred".to_owned(),
        NextReason::Fallback => match cands[index].usage.signed_out_at {
            Some(since) => format!(" signed-out-since={}", clock::rfc3339(since)),
            None => format!(
                " free-at={}",
                when(rank::free_at(cands[index].usage, model, now))
            ),
        },
        _ => String::new(),
    };
    store.log(
        now,
        &format!(
            "pick account={} reason={reason} strategy={} session={label} {}{why}",
            account.id,
            setup.rules.strategy.name(),
            facts(setup, &usages, id, model, now),
        ),
    );
    Some(Picked {
        home,
        ..Picked::new(&picking, store, account, false, now)
    })
}

/// The account a start that only prints usage runs on: the one with the most limits, because the pool can show only in those
/// the CLI prints. It needs no room, because the start uses none.
fn choose_for_usage<'a>(
    setup: &'a CliSetup,
    store: &Store,
    sessions: &Sessions,
    now: i64,
) -> Option<Picked<'a>> {
    let picking = sessions.pick(now);
    let usages = usages(setup, store, &picking.pending_until, None);
    let cands = candidates(setup, &usages, &picking.recent_starts);
    let ranked = rank::order(&cands, &setup.rules, None, now);
    let place = |index| ranked.iter().position(|&ranked| ranked == index);
    let limits = |index: usize| store.load(cands[index].id).windows.len();
    let signed_in = (0..cands.len()).filter(|&index| {
        rank::takes_new_sessions(&cands[index], now) && cands[index].usage.signed_out_at.is_none()
    });
    let index = signed_in.min_by_key(|&index| {
        let place = place(index).unwrap_or(usize::MAX);
        (Reverse(limits(index)), place)
    })?;
    let account = &setup.accounts[index];
    store.log(now, &format!("pick account={} reason=usage", account.id));
    Some(Picked::new(&picking, store, account, false, now))
}

/// Where `binary` resolves the way a spawn finds it: as given when it names a folder, else the first match on `PATH`.
/// Windows looks in the running program's own folder before `PATH`.
pub(crate) fn resolve(binary: &Path) -> Option<PathBuf> {
    if binary.components().count() > 1 {
        return Some(binary.to_path_buf());
    }
    let mut named = binary.as_os_str().to_owned();
    named.push(std::env::consts::EXE_SUFFIX);
    let own_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .filter(|_| cfg!(windows));
    let path = std::env::var_os("PATH").unwrap_or_default();
    own_dir
        .into_iter()
        .chain(std::env::split_paths(&path))
        .flat_map(|dir| [dir.join(binary), dir.join(&named)])
        .find(|candidate| candidate.is_file())
}

pub(crate) fn is_self(binary: &Path) -> bool {
    let canonical = |path: &Path| std::fs::canonicalize(path).ok();
    let me = std::env::current_exe().ok().and_then(|exe| canonical(&exe));
    me.is_some() && resolve(binary).and_then(|found| canonical(&found)) == me
}

/// Starts the real CLI on the chosen account and returns the exit code to use.
pub fn launch(
    adapter: &'static Adapter,
    setup: &CliSetup,
    store: &Store,
    sessions: &Sessions,
    args: Vec<OsString>,
) -> i32 {
    if is_self(&setup.binary) {
        eprintln!(
            "harness-switch: `{}` is harness-switch itself; set `binary` under [{}] to the real {}",
            setup.binary.display(),
            adapter.name,
            adapter.program
        );
        return 1;
    }
    let session = (adapter.session_id_arg)(&args);
    let home = || Some(sessions.home(session.as_deref()?));
    if (adapter.account_free)(&args) {
        let mut command = Command::new(&setup.binary);
        if adapter.name == crate::claude::ADAPTER.name {
            command.env_remove(crate::claude::TOKEN_ENV);
        }
        let ran = run_in_place(command.args(&args));
        return ran.unwrap_or_else(|error| cannot_start(setup, &error));
    }
    // With only one Codex account a usage reading cannot change the pick, so only an unsure sign-in is asked for. `status`
    // asks for both.
    let unsure = |account| refresh::unsure(adapter, account, &store.load(&account.id));
    if adapter.name != codex::ADAPTER.name
        || setup.accounts.len() > 1
        || setup.accounts.iter().any(unsure)
    {
        refresh::stale(adapter, setup, store, home().as_ref());
        // Asks again only where a login or a session has outdated the answer meanwhile.
        refresh::stale(adapter, setup, store, None);
    }
    let mut setup = match current(adapter, setup, store) {
        Ok(setup) => setup.clone(),
        Err(error) => {
            eprintln!("harness-switch: {error}");
            return 1;
        }
    };
    setup.rules.needs_week_room = adapter.needs_week_room(&args);
    let setup = &setup;
    // A session whose last run was refused goes on with that model.
    let last = || home()?.known?.last_run.model;
    let named = (adapter.model_arg)(&args);
    let model = named.or_else(|| last().filter(|_| adapter.last_turn.is_some()));
    let for_usage = (adapter.shows_usage)(&args)
        .then(|| choose_for_usage(setup, store, sessions, clock::now()))
        .flatten();
    let picked = for_usage.or_else(|| {
        choose(
            setup,
            store,
            sessions,
            session.as_deref(),
            model.as_deref(),
            priming(adapter, &args),
            clock::now(),
        )
    });
    let Some(mut picked) = picked else {
        let now = clock::now();
        let usages = store.load_all(&setup.accounts, Quota::Main);
        let why: Vec<_> = candidates(setup, &usages, &BTreeMap::new())
            .iter()
            .map(|cand| {
                let reason = rank::closed(cand, now).map_or("open", Closed::reason);
                format!("{} {reason}", cand.id)
            })
            .collect();
        eprintln!(
            "harness-switch: no {cli} account takes new sessions ({}), so nothing was started; `harness-switch account \
             enable {cli} <name>` brings back one you disabled, `harness-switch account restore {cli} <name>` one whose \
             provider restored it, and the config's `cordon` and `ends_at` the others",
            why.join(", "),
            cli = adapter.name,
        );
        return 1;
    };
    sessions.sweep(clock::now());
    let account = picked.account;
    if let Some(home) = picked.home.as_mut().filter(|home| home.is_not(&account.id)) {
        home.last_run.model = model.clone().filter(|_| adapter.last_turn.is_some());
    }
    picked.model = model;
    accounts::prepare(adapter, account);
    let supervised = (adapter.supervise)(&args);
    if !supervised || (adapter.prompts)(&args).is_none() {
        picked.start.prompted(clock::now());
    }
    let moves = |switching: &&Switching| supervised && (switching.moves)(&args);
    if let Some(switching) = adapter.switching.as_ref().filter(moves) {
        return supervise::run(adapter, switching, setup, store, sessions, args, picked);
    }
    // Without a stand-in, a killed run would leave the CLI at work. Then its output goes unread instead.
    if supervised && let Ok(stand_in) = StandIn::start() {
        if codex::drain::serves(adapter, setup, &args) {
            return codex::drain::run(adapter, setup, store, sessions, &args, picked, stand_in);
        }
        return observe::run(adapter, setup, store, sessions, &args, picked, stand_in);
    }
    // Then nobody sees its prompts either.
    picked.start.prompted(clock::now());
    passthrough(adapter, setup, store, &args, picked)
}

/// Nothing here reads what the CLI prints. At home the start itself records the session. Away from home its end has to say
/// whether the account served it, so the wrapper stays for that one start. It stays for one with a private file too. Whether the
/// account refused the model is left for the session's next start to ask.
fn passthrough(
    adapter: &Adapter,
    setup: &CliSetup,
    store: &Store,
    args: &[OsString],
    picked: Picked<'_>,
) -> i32 {
    let Picked {
        account,
        mut home,
        model,
        ..
    } = picked;
    let mut command = match adapter.command(&setup.binary, account, args) {
        Ok(command) => command,
        Err(error) => {
            eprintln!("harness-switch: {error}");
            return 1;
        }
    };
    if let Some(home) = &mut home {
        if adapter.models.is_some() {
            let unread = Unread {
                account: account.id.clone(),
                since: clock::now_ms(),
            };
            home.last_run = LastRun {
                model: model.clone(),
                unread: Some(unread),
            };
        }
        home.ran_on(&account.id, false);
    }
    let away = home.clone().filter(|home| home.is_not(&account.id));
    let one_shot = (adapter.one_shot)(args);
    let ran = if away.is_some() || private::held() {
        let settles = !one_shot && io::stdout().is_terminal();
        let served = |home: &mut Option<Home>| {
            if one_shot {
                observe::serve_model(store, &account.id, model.as_deref());
                if let Some(home) = home {
                    home.last_run.unread = None;
                }
            }
        };
        run_and_wait(&command, account, away, settles, served)
    } else {
        run_in_place(&mut command)
    };
    ran.unwrap_or_else(|error| {
        if let Some(home) = &mut home {
            home.never_ran();
        }
        cannot_start(setup, &error)
    })
}

fn cannot_start(setup: &CliSetup, error: &io::Error) -> i32 {
    let binary = setup.binary.display();
    eprintln!("harness-switch: cannot start {binary}: {error}");
    proc::NOT_STARTED
}

/// Runs the CLI as a child and ends as it did, for a start `away` from the session's home or one with a private file to
/// remove. A session `away` from home moves to `account` when the CLI ends well, after `served`, or, if it `settles`, once it
/// has lasted.
fn run_and_wait(
    command: &Command,
    account: &Account,
    mut away: Option<Home>,
    settles: bool,
    served: impl FnOnce(&mut Option<Home>),
) -> io::Result<i32> {
    let lasts = away.clone().filter(|_| settles);
    let into = account.id.clone();
    let status = proc::run_in_foreground(command, || {
        let Some(mut home) = lasts else {
            return;
        };
        thread::spawn(move || {
            // In steps, because a sleep goes on while Ctrl-Z has us stopped. Of that time one step counts at most.
            for _ in 0..60 {
                thread::sleep(settled() / 60);
            }
            home.ran_on(&into, true);
        });
    })?;
    if status.success() {
        served(&mut away);
        if let Some(home) = &mut away {
            home.ran_on(&account.id, true);
        }
    }
    // The next line may not return.
    private::remove_all();
    Ok(proc::end_as(status))
}

/// [`SETTLED`], or what a test of a debug build says.
fn settled() -> Duration {
    let named = std::env::var("HARNESS_SWITCH_TEST_SETTLED_MS").ok();
    let named = named.filter(|_| cfg!(debug_assertions));
    let millis = named.and_then(|millis| millis.parse().ok());
    millis.map_or(SETTLED, Duration::from_millis)
}

/// Unix replaces this process, so bytes, signals and exit code are the CLI's own.
#[cfg(unix)]
fn run_in_place(command: &mut Command) -> io::Result<i32> {
    use std::os::unix::process::CommandExt;
    Err(command.exec())
}

/// Windows cannot replace a process, so the CLI runs as a child that shares our stdio and console.
#[cfg(not(unix))]
fn run_in_place(command: &mut Command) -> io::Result<i32> {
    proc::run_status(command).map(proc::exit_code)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::rank::Rules;
    use crate::scratch::Scratch;
    use crate::usage::{UsageUpdate, Window};

    const NOW: i64 = 30_000_000 * crate::sessions::PRIME_SPACING;
    const DAY: i64 = 86_400;
    const S1: &str = "0b8f6a52-3d7e-4a19-8c24-6f1e9d7b5a30";
    const S2: &str = "1c9f7b63-4e8f-4b2a-9d35-7a2f0e8c6b41";

    struct World {
        setup: CliSetup,
        store: Store,
        sessions: Sessions,
        _dir: Scratch,
    }

    fn account(name: &str) -> Account {
        Account {
            id: AccountId::new(name),
            home: PathBuf::from(name),
            priority: 0,
            ends_at: None,
            cordon: false,
        }
    }

    fn seen(store: &Store, name: &str, windows: &[(&str, f64, i64)], at: i64) {
        let windows = windows
            .iter()
            .map(|&(window, used, resets_at)| (window.to_owned(), Window::new(used, resets_at)))
            .collect();
        let update = UsageUpdate {
            windows,
            blocked_until: None,
        };
        store
            .update(&AccountId::new(name), update, at)
            .expect("seed usage");
    }

    fn world(name: &str, prime_idle_windows: bool) -> World {
        let dir = Scratch::new(&format!("launch-{name}"));
        let setup = CliSetup {
            binary: PathBuf::from("claude"),
            accounts: ["busy", "idle", "spare"].map(account).to_vec(),
            rules: Rules {
                prime_idle_windows,
                ..Rules::default()
            },
            sticky_seconds: 3600,
        };
        let store = Store::new(&dir, "claude");
        seen(
            &store,
            "busy",
            &[
                ("five_hour", 0.5, NOW + 3600),
                ("seven_day", 0.5, NOW + DAY),
            ],
            NOW - 5,
        );
        for (name, due) in [("idle", NOW + 3 * DAY), ("spare", NOW + 6 * DAY)] {
            seen(
                &store,
                name,
                &[("five_hour", 0.2, NOW - 100), ("seven_day", 0.1, due)],
                NOW - 200,
            );
        }
        World {
            setup,
            store,
            sessions: Sessions::new(&dir, "claude"),
            _dir: dir,
        }
    }

    impl World {
        fn start(&self, session: Option<&str>, priming: Priming, now: i64) -> &str {
            choose(
                &self.setup,
                &self.store,
                &self.sessions,
                session,
                None,
                priming,
                now,
            )
            .map_or("-", |mut picked| {
                picked.start.prompted(now);
                picked.account.id.as_str()
            })
        }
    }

    #[test]
    fn a_preference_is_for_new_sessions_and_stops_at_expiry() {
        let world = world("preference", true);
        world
            .sessions
            .bind(S1, &AccountId::new("busy"), NOW - DAY)
            .expect("bind");
        world
            .store
            .prefer(&crate::store::Preference {
                account: AccountId::new("spare"),
                expires_at: Some(NOW + 1),
            })
            .expect("prefer");
        assert_eq!(world.start(Some(S1), Priming::On, NOW), "busy");
        assert_eq!(world.start(Some(S2), Priming::On, NOW), "spare");
        assert_eq!(world.start(None, Priming::On, NOW + 1), "idle");
        let spent = [("five_hour", 1.0, NOW + 3600)];
        seen(&world.store, "busy", &spent, NOW);
        assert_eq!(world.start(Some(S1), Priming::On, NOW), "idle");
    }

    fn args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn only_stream_json_claude_starts_of_a_new_conversation_prime() {
        let stream = [
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
        ];
        let claude = &crate::claude::ADAPTER;
        assert_eq!(priming(claude, &args(&stream)), Priming::On);
        for flag in [
            "--continue",
            "-c",
            "--resume",
            "--resume=fix the bug",
            "--fork-session",
        ] {
            let mut with = args(&stream);
            with.push(flag.into());
            assert_eq!(priming(claude, &with), Priming::Off, "{flag}");
        }
        for (print, expected) in [
            ("-p", Priming::On),
            ("-cp", Priming::Off),
            ("-pc", Priming::Off),
        ] {
            let run = args(&[print, "hi", "--output-format", "stream-json"]);
            assert_eq!(priming(claude, &run), expected, "{print}");
        }
        assert_eq!(priming(claude, &args(&["-p", "hi"])), Priming::Off);
        let mut json = args(&["-p", "hi", "--output-format", "json"]);
        assert_eq!(priming(claude, &json), Priming::Off);
        json.push("--verbose".into());
        assert_eq!(priming(claude, &json), Priming::On);
        assert_eq!(
            priming(&crate::codex::ADAPTER, &args(&["app-server"])),
            Priming::Off
        );
    }

    #[test]
    fn a_new_session_primes_an_idle_account_only_when_on() {
        let start = |name, on, priming| world(name, on).start(Some(S1), priming, NOW).to_owned();
        assert_eq!(start("prime-on", true, Priming::On), "idle");
        assert_eq!(start("prime-off", false, Priming::On), "busy");
        assert_eq!(start("prime-plain", true, Priming::Off), "busy");
    }

    #[test]
    fn a_session_that_ran_before_never_primes_even_when_its_account_is_gone() {
        let world = world("prime-bound", true);
        let bind = |session, account| {
            world
                .sessions
                .bind(session, &AccountId::new(account), NOW - 600)
                .expect("bind");
        };
        bind(S1, "busy");
        assert_eq!(world.start(Some(S1), Priming::On, NOW), "busy");
        bind(S2, "gone");
        assert_eq!(world.start(Some(S2), Priming::On, NOW), "busy");
    }

    #[test]
    fn with_every_account_blocked_a_new_session_waits_on_the_open_one_that_frees_first() {
        let mut world = world("all-blocked", false);
        world.setup.accounts[0].cordon = true;
        world.setup.accounts[1].ends_at = Some(NOW - 1);
        for (name, wait) in [("busy", 100), ("idle", 200), ("spare", 900)] {
            let blocked = UsageUpdate {
                blocked_until: Some(NOW + wait),
                ..UsageUpdate::default()
            };
            world
                .store
                .update(&AccountId::new(name), blocked, NOW)
                .expect("block");
        }
        assert_eq!(world.start(None, Priming::Off, NOW), "spare");
    }

    #[test]
    fn with_no_open_account_nothing_new_starts_but_a_warm_session_stays() {
        let mut world = world("none-open", false);
        world.setup.accounts[0].cordon = true;
        world.setup.accounts[1].ends_at = Some(NOW - 1);
        world.setup.accounts[2].cordon = true;
        world
            .sessions
            .bind(S1, &AccountId::new("busy"), NOW - 600)
            .expect("bind");
        assert_eq!(world.start(None, Priming::Off, NOW), "-");
        assert_eq!(world.start(Some(S2), Priming::Off, NOW), "-");
        assert_eq!(world.start(Some(S1), Priming::Off, NOW), "busy");
    }

    #[test]
    fn a_disabled_account_takes_no_session_while_a_cordoned_one_keeps_its_bound_sessions() {
        let mut world = world("disabled", false);
        let set = |world: &World, name, disabled| {
            world
                .store
                .set_disabled_by_user(&AccountId::new(name), disabled)
                .expect("set");
        };
        for session in [S1, S2] {
            world
                .sessions
                .bind(session, &AccountId::new("busy"), NOW - 600)
                .expect("bind");
        }
        set(&world, "busy", true);
        seen(
            &world.store,
            "busy",
            &[("five_hour", 0.5, NOW + 3600)],
            NOW - 5,
        );
        assert_eq!(world.start(None, Priming::Off, NOW), "idle");
        assert_eq!(
            world.start(Some(S1), Priming::Off, NOW),
            "idle",
            "a bound session resumes elsewhere, even after a new usage reading"
        );
        set(&world, "busy", false);
        world.setup.accounts[0].cordon = true;
        assert_eq!(world.start(Some(S2), Priming::Off, NOW), "busy");
        assert_eq!(world.start(None, Priming::Off, NOW), "idle");
    }

    #[test]
    fn with_every_account_disabled_nothing_starts_and_enabling_lifts_no_limit() {
        let world = world("all-disabled", false);
        let set = |name, disabled| {
            world
                .store
                .set_disabled_by_user(&AccountId::new(name), disabled)
                .expect("set");
        };
        for (name, wait) in [("busy", 100), ("spare", 900)] {
            let blocked = UsageUpdate {
                blocked_until: Some(NOW + wait),
                ..UsageUpdate::default()
            };
            world
                .store
                .update(&AccountId::new(name), blocked, NOW)
                .expect("block");
        }
        set("busy", true);
        set("idle", true);
        assert_eq!(
            world.start(None, Priming::Off, NOW),
            "spare",
            "the account that frees first is disabled, so it is not the fallback"
        );
        set("spare", true);
        assert_eq!(world.start(None, Priming::Off, NOW), "-");
        set("busy", false);
        set("busy", false);
        assert_eq!(
            world.store.load(&AccountId::new("busy")).blocked_until,
            Some(NOW + 100)
        );
        assert_eq!(world.start(None, Priming::Off, NOW + 101), "busy");
    }

    #[test]
    fn enable_and_restore_each_lift_only_their_own_disable() {
        let world = world("both-disables", false);
        let busy = AccountId::new("busy");
        world.sessions.bind(S1, &busy, NOW - 600).expect("bind");
        world.store.disable(&busy, NOW).expect("provider");
        world.store.set_disabled_by_user(&busy, true).expect("user");
        assert_eq!(world.start(Some(S1), Priming::Off, NOW), "idle");
        world
            .store
            .set_disabled_by_user(&busy, false)
            .expect("enable");
        assert_eq!(
            world.start(None, Priming::Off, NOW),
            "idle",
            "still provider-disabled"
        );
        world.store.set_disabled_by_user(&busy, true).expect("user");
        assert!(world.store.restore(&busy).expect("restore"));
        assert_eq!(
            world.start(None, Priming::Off, NOW),
            "idle",
            "still disabled by the user"
        );
        world
            .store
            .set_disabled_by_user(&busy, false)
            .expect("enable");
        assert_eq!(world.start(None, Priming::Off, NOW), "busy");

        world.store.disable(&busy, NOW).expect("provider");
        for name in ["idle", "spare"] {
            world
                .store
                .set_disabled_by_user(&AccountId::new(name), true)
                .expect("user");
        }
        assert_eq!(
            world.start(None, Priming::Off, NOW),
            "-",
            "no fallback to either kind"
        );
    }

    #[test]
    fn a_burst_primes_once_per_minute_and_each_account_once() {
        let world = world("prime-burst", true);
        assert_eq!(world.start(Some(S1), Priming::On, NOW), "idle");
        assert_eq!(world.start(Some(S2), Priming::On, NOW + 1), "busy");
        assert_eq!(world.start(None, Priming::On, NOW + 2), "busy");
        assert_eq!(
            world.start(None, Priming::On, NOW + 60),
            "spare",
            "next minute: the other idle account, not `idle` again"
        );
        assert_eq!(world.start(None, Priming::On, NOW + 120), "busy");
    }

    #[test]
    fn a_start_holds_the_test_of_an_unpaid_account_while_it_may_get_a_prompt_and_from_that_prompt()
    {
        let world = world("unpaid-test", false);
        let busy = AccountId::new("busy");
        let due = world.store.unpaid(&busy, NOW).expect("unpaid");
        let opened = |now| {
            let (setup, store, sessions) = (&world.setup, &world.store, &world.sessions);
            choose(setup, store, sessions, None, None, Priming::Off, now).expect("a pick")
        };
        let name = |picked: &Picked<'_>| picked.account.id.to_string();
        assert_eq!(name(&opened(due - 1)), "idle");

        let check = opened(due);
        assert_eq!(name(&check), "busy");
        assert_eq!(name(&opened(due + 1)), "idle");
        drop(check);
        let mut late = opened(due + 2);
        assert_eq!(name(&late), "busy", "the first one had no prompt");
        assert_eq!(name(&opened(due + 16)), "idle");
        assert_eq!(name(&opened(due + 17)), "busy", "it has waited too long");
        late.start.prompted(due + 60);
        assert_eq!(name(&opened(due + 179)), "idle");
        assert_eq!(name(&opened(due + 180)), "busy", "it has told nothing");
    }
}
