use std::ffi::OsString;
use std::path::Path;

use crate::adapter::{self, ADAPTERS, Adapter};
use crate::cli::{self, Command};
use crate::config::{self, CliSetup, Config};
use crate::paths::Paths;
use crate::remote::{self, RemoteCommand};
use crate::sessions::Sessions;
use crate::status::{AccountReport, Report};
use crate::store::{Preference, Store};
use crate::usage::{AccountId, Quota};
use crate::{accounts, clock, help, launch, proc, refresh, status};

fn fail(message: impl std::fmt::Display, code: i32) -> i32 {
    eprintln!("harness-switch: {message}");
    code
}

fn adapter_named(name: &str) -> Result<&'static Adapter, i32> {
    adapter::lookup(name).ok_or_else(|| {
        let known: Vec<_> = ADAPTERS.iter().map(|adapter| adapter.name).collect();
        fail(
            format!("unknown cli `{name}` (known: {})", known.join(", ")),
            2,
        )
    })
}

fn load_config(paths: &Paths) -> Result<Config, i32> {
    config::load(&paths.config_file).map_err(|error| fail(error, 1))
}

fn setup_for(adapter: &Adapter, paths: &Paths, config: &Config) -> Result<CliSetup, i32> {
    config::resolve(
        adapter,
        config.get(adapter.name),
        &paths.accounts_root(adapter.name),
    )
    .map_err(|error| fail(error, 1))
}

fn selected(cli: Option<&str>) -> Result<Vec<&'static Adapter>, i32> {
    match cli {
        Some(name) => Ok(vec![adapter_named(name)?]),
        None => Ok(ADAPTERS.to_vec()),
    }
}

/// What puts a disabled account back in use: one step per disable that holds it.
fn way_back(cli: &str, name: &str, by_user: bool, by_provider: bool) -> String {
    let enable = format!("run `harness-switch account enable {cli} {name}`");
    let restore =
        format!("once its provider restores it, run `harness-switch account restore {cli} {name}`");
    match (by_user, by_provider) {
        (true, true) => format!("to use it again, {enable} and, {restore}"),
        (true, false) => format!("to use it again, {enable}"),
        (false, _) => restore,
    }
}

/// One line per account in use whose sign-in is gone, with the command that signs it in.
fn sign_in_steps(paths: &Paths, adapter: &Adapter, report: &Report) -> String {
    let gone = report.accounts.iter().filter(|account| {
        account.signed_out_since.is_some() && !account.disabled && account.disabled_since.is_none()
    });
    let step = |account: &AccountReport| {
        let name = &account.account;
        let managed = paths.accounts_root(adapter.name).join(name);
        if Path::new(&account.home) == managed {
            let cli = adapter.name;
            return format!("account {name}: run `harness-switch account add {cli} {name}`\n");
        }
        let login = [&[adapter.program], adapter.login_args].concat().join(" ");
        format!(
            "account {name}: run `{login}` with the home {}\n",
            account.home
        )
    };
    gone.map(|account| format!("signed out, {}", step(account)))
        .collect()
}

fn check_sign_in(adapter: &Adapter, paths: &Paths, config: &Config, name: &str) {
    let Ok(setup) = setup_for(adapter, paths, config) else {
        return;
    };
    let Some(account) = setup.accounts.iter().find(|a| a.id.as_str() == name) else {
        eprintln!(
            "harness-switch: account {name} is not in the [{}] pool; check `homes` in the config",
            adapter.name
        );
        return;
    };
    let store = Store::new(&paths.state_dir, adapter.name);
    let usage = store.load(&account.id);
    if usage.disabled() {
        eprintln!(
            "harness-switch: account {name} stays disabled; {}",
            way_back(
                adapter.name,
                name,
                usage.disabled_by_user,
                usage.disabled_at.is_some()
            )
        );
        return;
    }
    if refresh::account_now(adapter, &setup, &store, account) {
        eprintln!(
            "harness-switch: account {name} is signed in; see `harness-switch status {}`",
            adapter.name
        );
    } else {
        eprintln!(
            "harness-switch: {} reports no usage for account {name}; if the sign-in did not finish, run `harness-switch account add {} {name}` again",
            adapter.program, adapter.name
        );
    }
}

/// The account `name` of the adapter's pool, with that CLI's setup and state store.
fn pool_account(adapter: &Adapter, name: &str) -> Result<(CliSetup, Store, AccountId), i32> {
    let paths = Paths::from_env().map_err(|e| fail(e, 1))?;
    let setup = setup_for(adapter, &paths, &load_config(&paths)?)?;
    let cli = adapter.name;
    let Some(account) = setup.accounts.iter().find(|a| a.id.as_str() == name) else {
        return Err(fail(
            format!(
                "account {name} is not in the [{cli}] pool; see `harness-switch account list {cli}`"
            ),
            1,
        ));
    };
    let id = account.id.clone();
    Ok((setup, Store::new(&paths.state_dir, cli), id))
}

/// `account disable` (`disabled`) and `account enable`. Only the user's own flag changes: the account's usage, any
/// limit on it, a provider's disable, its config options and its home stay as they are, so a repeat is harmless.
fn set_disabled(cli: &str, name: &str, disabled: bool) -> Result<i32, i32> {
    let adapter = adapter_named(cli)?;
    let cli = adapter.name;
    let (setup, store, id) = pool_account(adapter, name)?;
    let was = store
        .set_disabled_by_user(&id, disabled)
        .map_err(|e| fail(format!("cannot record account {name}: {e}"), 1))?;
    let now = clock::now();
    let state = if disabled { "disabled" } else { "enabled" };
    if was == disabled {
        eprintln!("harness-switch: account {name} was already {state}");
    } else {
        store.log(now, &format!("{state} account={name} by=user"));
        eprintln!("harness-switch: account {name} is {state}");
    }
    let usage = store.load(&id);
    if disabled {
        eprintln!(
            "harness-switch: new and resumed {cli} sessions skip it, running ones keep going; {}",
            way_back(
                cli,
                name,
                usage.disabled_by_user,
                usage.disabled_at.is_some()
            )
        );
        let usages = store.load_all(&setup.accounts, Quota::Main);
        let cands = launch::candidates(&setup, &usages, &Default::default());
        if !cands
            .iter()
            .any(|cand| crate::rank::takes_new_sessions(cand, now))
        {
            eprintln!(
                "harness-switch: no {cli} account takes new sessions now, so `harness-switch {cli}` starts nothing \
                 new until one is back"
            );
        }
    } else if usage.disabled_at.is_some() {
        eprintln!(
            "harness-switch: its provider disabled it too, so nothing starts there until `harness-switch account \
             restore {cli} {name}`"
        );
    } else if let Some(until) = usage.blocked_until.filter(|&until| until > now) {
        eprintln!(
            "harness-switch: its usage limit still holds until {}",
            clock::rfc3339(until)
        );
    }
    Ok(0)
}

/// `account restore`: lifts only the provider's disable, never the user's own.
fn restore(cli: &str, name: &str) -> Result<i32, i32> {
    let adapter = adapter_named(cli)?;
    let (_, store, id) = pool_account(adapter, name)?;
    if !store.restore(&id).map_err(|e| fail(e, 1))? {
        eprintln!("harness-switch: account {name} was not disabled by its provider");
        return Ok(0);
    }
    store.log(clock::now(), &format!("restore account={name}"));
    if store.load(&id).disabled_by_user {
        eprintln!(
            "harness-switch: account {name} is no longer disabled by its provider, but you disabled it; \
             `harness-switch account enable {cli} {name}` brings it back",
            cli = adapter.name
        );
    } else {
        eprintln!("harness-switch: account {name} can be picked again");
    }
    Ok(0)
}

pub fn run(argv: &[OsString]) -> i32 {
    if argv == [proc::WITNESS] {
        return proc::witness();
    }
    #[cfg(unix)]
    if let [_, first, with, cli @ ..] = argv
        && first == proc::BECOME
        && let Some(code) = proc::try_become_cli(with, cli)
    {
        return code;
    }
    match cli::parse(argv) {
        Ok(command) => dispatch(command).unwrap_or_else(|code| code),
        Err(message) => fail(message, 2),
    }
}

fn dispatch(command: Command) -> Result<i32, i32> {
    match command {
        Command::CheckClaudeWeek => {
            let paths = Paths::from_env().map_err(|e| fail(e, 1))?;
            let resolve = || setup_for(&crate::claude::ADAPTER, &paths, &load_config(&paths)?);
            let setup = resolve()?;
            crate::claude::check_week::run(&setup, &paths.state_dir, || {
                resolve().is_ok_and(|current| current == setup)
            })
            .map_err(|error| fail(error, 1))?;
            Ok(0)
        }
        Command::Run { cli, args } => {
            let adapter = adapter_named(&cli)?;
            let paths = Paths::from_env().map_err(|e| fail(e, 1))?;
            let setup = setup_for(adapter, &paths, &load_config(&paths)?)?;
            let store = Store::new(&paths.state_dir, adapter.name);
            let sessions = Sessions::new(&paths.state_dir, adapter.name);
            let code = launch::launch(adapter, &setup, &store, &sessions, args);
            crate::private::remove_all();
            Ok(code)
        }
        Command::Help(Some(page)) => {
            print!("{page}");
            Ok(0)
        }
        Command::Help(None) => {
            print!(
                "{}",
                help::main_page(ADAPTERS, Paths::from_env().ok().as_ref())
            );
            Ok(0)
        }
        Command::Version => {
            println!("harness-switch {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        Command::Status {
            cli,
            json,
            refresh_usage,
        } => {
            let adapters = selected(cli.as_deref())?;
            let paths = Paths::from_env().map_err(|e| fail(e, 1))?;
            let config = load_config(&paths)?;
            let mut code = 0;
            let mut reports = Vec::new();
            for adapter in adapters {
                match setup_for(adapter, &paths, &config) {
                    Ok(setup) => {
                        let store = Store::new(&paths.state_dir, adapter.name);
                        if let Some(name) = &refresh_usage {
                            let Some(account) =
                                setup.accounts.iter().find(|it| it.id.as_str() == name)
                            else {
                                return Err(fail("unknown Codex account for --refresh-usage", 2));
                            };
                            refresh::stale_codex_windows(&setup, &store, account).map_err(
                                |error| fail(format!("cannot refresh Codex usage: {error}"), 1),
                            )?;
                        } else {
                            refresh::stale_for_status(adapter, &setup, &store);
                        }
                        let sessions = Sessions::new(&paths.state_dir, adapter.name);
                        reports.push(status::report(
                            adapter,
                            &setup,
                            &store,
                            &sessions,
                            clock::now(),
                        ));
                    }
                    Err(failed) => code = failed,
                }
            }
            if json {
                print!("{}", status::json(&reports));
            } else {
                for report in &reports {
                    let adapter = adapter_named(report.cli)?;
                    let steps = sign_in_steps(&paths, adapter, report);
                    print!("{}{steps}", status::table(report));
                }
            }
            Ok(code)
        }
        Command::AccountAdd { cli, name } => {
            let adapter = adapter_named(&cli)?;
            let paths = Paths::from_env().map_err(|e| fail(e, 1))?;
            let config = load_config(&paths)?;
            let binary = config::binary(adapter, config.get(adapter.name));
            let code = accounts::add(adapter, &paths, &binary, &name).map_err(|e| fail(e, 1))?;
            let store = Store::new(&paths.state_dir, adapter.name);
            let id = AccountId::new(name.as_str());
            // Only agy needs a usage reading to tell whether the login finished.
            let checked = adapter.name == crate::antigravity::ADAPTER.name;
            let usage = store.load(&id);
            let recorded = match code {
                0 if checked => store.sign_in(&id, clock::now()),
                0 => store.confirm_sign_in(&id, clock::now()),
                // The login can have changed the sign-in all the same, so the next start checks after any exit code. Not on a
                // signed-in Claude account, which a start would not check, and `check-week` needs the time of its reading.
                _ if adapter.check.reports_usage
                    || usage.signed_out_at.is_some()
                    || usage.never_signed_in() =>
                {
                    store.expire(&id)
                }
                _ => Ok(()),
            };
            if let Err(error) = recorded {
                eprintln!("harness-switch: cannot record the sign-in: {error}");
            }
            if checked && code == 0 {
                check_sign_in(adapter, &paths, &config, &name);
            }
            Ok(code)
        }
        Command::AccountPrefer {
            cli,
            name,
            expires_at,
        } => {
            let adapter = adapter_named(&cli)?;
            let (_, store, account) = pool_account(adapter, &name)?;
            if expires_at.is_some_and(|until| until <= clock::now()) {
                return Err(fail("--until must be in the future", 2));
            }
            store
                .prefer(&Preference {
                    account,
                    expires_at,
                })
                .map_err(|e| fail(format!("cannot save preference: {e}"), 1))?;
            let until = expires_at.map_or_else(|| "cleared".to_owned(), clock::rfc3339);
            eprintln!(
                "harness-switch: {} prefers {name} until {until}",
                adapter.name
            );
            Ok(0)
        }
        Command::AccountUnprefer { cli } => {
            let adapter = adapter_named(&cli)?;
            let paths = Paths::from_env().map_err(|e| fail(e, 1))?;
            Store::new(&paths.state_dir, adapter.name)
                .unprefer()
                .map_err(|e| fail(format!("cannot clear preference: {e}"), 1))?;
            eprintln!("harness-switch: {} has no preferred account", adapter.name);
            Ok(0)
        }
        Command::AccountRestore { cli, name } => restore(&cli, &name),
        Command::AccountList { cli } => {
            let adapters = selected(cli.as_deref())?;
            let paths = Paths::from_env().map_err(|e| fail(e, 1))?;
            let config = load_config(&paths)?;
            let mut code = 0;
            for adapter in adapters {
                match setup_for(adapter, &paths, &config) {
                    Ok(setup) => {
                        let store = Store::new(&paths.state_dir, adapter.name);
                        print!("{}", accounts::list(&setup, &store));
                    }
                    Err(failed) => code = failed,
                }
            }
            Ok(code)
        }
        Command::AccountDisable { cli, name } => set_disabled(&cli, &name, true),
        Command::AccountEnable { cli, name } => set_disabled(&cli, &name, false),
        Command::Remote(cmd) => dispatch_remote(cmd),
    }
}

fn dispatch_remote(command: RemoteCommand) -> Result<i32, i32> {
    let cli = match &command {
        RemoteCommand::Check { cli, .. }
        | RemoteCommand::Start { cli, .. }
        | RemoteCommand::Next { cli, .. }
        | RemoteCommand::Record { cli, .. }
        | RemoteCommand::End { cli, .. } => cli.as_str(),
    };
    let adapter = adapter_named(cli)?;
    let paths = Paths::from_env().map_err(|e| fail(e, 1))?;
    let setup = setup_for(adapter, &paths, &load_config(&paths)?)?;
    let store = Store::new(&paths.state_dir, adapter.name);
    let sessions = Sessions::new(&paths.state_dir, adapter.name);
    let code = match command {
        RemoteCommand::Check {
            model,
            session,
            allow,
            json,
            ..
        } => remote::check(
            adapter,
            &paths,
            &setup,
            &store,
            &sessions,
            model.as_deref(),
            session.as_deref(),
            &allow,
            json,
        ),
        RemoteCommand::Start {
            run_id,
            model,
            session,
            allow,
            ttl,
            json,
            ..
        } => remote::start(
            adapter, &paths, &setup, &store, &sessions, &run_id, model, session, &allow, ttl, json,
        ),
        RemoteCommand::Next {
            run_id,
            step,
            output,
            model,
            session,
            allow,
            ttl,
            json,
            ..
        } => remote::next(
            adapter,
            &paths,
            &setup,
            &store,
            &sessions,
            &run_id,
            step,
            output.as_deref(),
            model,
            session,
            &allow,
            ttl,
            json,
        ),
        RemoteCommand::Record {
            run_id,
            output,
            json,
            ..
        } => remote::record(
            adapter,
            &setup,
            &store,
            &sessions,
            &run_id,
            output.as_deref(),
            json,
        ),
        RemoteCommand::End {
            run_id,
            output,
            json,
            ..
        } => remote::end(
            adapter,
            &setup,
            &store,
            &sessions,
            &run_id,
            output.as_deref(),
            json,
        ),
    };
    Ok(code)
}
