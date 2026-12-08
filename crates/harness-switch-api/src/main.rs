use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use harness_switch::clock;
use harness_switch::config;
use harness_switch::paths::Paths;
use harness_switch_api::api::Api;
use harness_switch_api::server;
use harness_switch_api::settings::{self, Flags};

const USAGE: &str = "usage: harness-switch-api [--config FILE] [--listen HOST:PORT] [--management-key-file FILE] [--ui-path FILE]

Serves the recorded account usage over a read-only, loopback-only HTTP API that follows the
CLIProxyAPI management routes. Settings come from the [api] table of the wrapper's config file;
flags win. Default listen address: 127.0.0.1:8318.";

struct Args {
    config: Option<PathBuf>,
    flags: Flags,
}

fn parse(argv: &[OsString]) -> Result<Option<Args>, String> {
    let mut args = Args {
        config: None,
        flags: Flags::default(),
    };
    let mut iter = argv.iter();
    while let Some(arg) = iter.next() {
        let flag = arg.to_string_lossy();
        let mut value = || {
            iter.next()
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match flag.as_ref() {
            "-h" | "--help" => return Ok(None),
            "--config" => args.config = Some(value()?.into()),
            "--listen" => args.flags.listen = Some(value()?.to_string_lossy().into_owned()),
            "--management-key-file" => args.flags.management_key_file = Some(value()?.into()),
            "--ui-path" => args.flags.ui_path = Some(value()?.into()),
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    Ok(Some(args))
}

fn run(argv: &[OsString]) -> Result<(), String> {
    let Some(args) = parse(argv)? else {
        println!("{USAGE}");
        return Ok(());
    };
    let mut paths = Paths::from_env().map_err(|error| error.to_string())?;
    if let Some(config) = args.config {
        paths.config_file = config;
    }
    let (_, section) = config::load_file(&paths.config_file).map_err(|error| error.to_string())?;
    let settings = settings::resolve(&section, args.flags)?;
    if settings.key.is_none() {
        eprintln!(
            "harness-switch-api: no management key is set (api.management_key_file); every management route answers 404"
        );
    }
    let api = Api {
        server_id: server::server_id(&paths.state_dir),
        paths,
        key: settings.key,
        ui_path: settings.ui_path,
        clock: clock::now,
    };
    let running = server::start(api, settings.listen)?;
    eprintln!("harness-switch-api: listening on http://{}", running.addr());
    running.wait();
    Ok(())
}

fn main() -> ExitCode {
    let argv: Vec<OsString> = std::env::args_os().skip(1).collect();
    match run(&argv) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("harness-switch-api: {message}");
            ExitCode::from(2)
        }
    }
}
