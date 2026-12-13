use std::ffi::OsString;

use crate::adapter::{self, ADAPTERS, Adapter};
use crate::cli::{self, Command};
use crate::config::{self, CliSetup, Config};
use crate::paths::Paths;
use crate::sessions::Sessions;
use crate::store::Store;
use crate::{accounts, clock, help, launch, refresh, status};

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
    if store.load(&account.id).disabled_at.is_some() {
        eprintln!(
            "harness-switch: account {name} stays disabled; once its provider restores it, run `harness-switch account restore {} {name}`",
            adapter.name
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

pub fn run(argv: &[OsString]) -> i32 {
    match cli::parse(argv) {
        Ok(command) => dispatch(command).unwrap_or_else(|code| code),
        Err(message) => fail(message, 2),
    }
}

fn dispatch(command: Command) -> Result<i32, i32> {
    match command {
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
        Command::Status { cli, json } => {
            let adapters = selected(cli.as_deref())?;
            let paths = Paths::from_env().map_err(|e| fail(e, 1))?;
            let config = load_config(&paths)?;
            let mut code = 0;
            let mut reports = Vec::new();
            for adapter in adapters {
                match setup_for(adapter, &paths, &config) {
                    Ok(setup) => {
                        let store = Store::new(&paths.state_dir, adapter.name);
                        refresh::stale(adapter, &setup, &store);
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
                reports
                    .iter()
                    .for_each(|report| print!("{}", status::table(report)));
            }
            Ok(code)
        }
        Command::AccountAdd { cli, name } => {
            let adapter = adapter_named(&cli)?;
            let paths = Paths::from_env().map_err(|e| fail(e, 1))?;
            let config = load_config(&paths)?;
            let binary = config::binary(adapter, config.get(adapter.name));
            let code = accounts::add(adapter, &paths, &binary, &name).map_err(|e| fail(e, 1))?;
            if code == 0 && adapter.usage_args.is_some() {
                check_sign_in(adapter, &paths, &config, &name);
            }
            Ok(code)
        }
        Command::AccountRestore { cli, name } => {
            let adapter = adapter_named(&cli)?;
            let paths = Paths::from_env().map_err(|e| fail(e, 1))?;
            let setup = setup_for(adapter, &paths, &load_config(&paths)?)?;
            let Some(account) = setup.accounts.iter().find(|a| a.id.as_str() == name) else {
                return Err(fail(
                    format!(
                        "account {name} is not in the [{}] pool; see `harness-switch account list {}`",
                        adapter.name, adapter.name
                    ),
                    1,
                ));
            };
            let store = Store::new(&paths.state_dir, adapter.name);
            if !store.restore(&account.id).map_err(|e| fail(e, 1))? {
                eprintln!("harness-switch: account {name} was not disabled");
                return Ok(0);
            }
            store.log(clock::now(), &format!("restore account={name}"));
            eprintln!("harness-switch: account {name} can be picked again");
            Ok(0)
        }
        Command::AccountList { cli } => {
            let adapters = selected(cli.as_deref())?;
            let paths = Paths::from_env().map_err(|e| fail(e, 1))?;
            let config = load_config(&paths)?;
            let mut code = 0;
            for adapter in adapters {
                match setup_for(adapter, &paths, &config) {
                    Ok(setup) => print!("{}", accounts::list(&setup)),
                    Err(failed) => code = failed,
                }
            }
            Ok(code)
        }
    }
}
