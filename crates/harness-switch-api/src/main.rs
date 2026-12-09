use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use harness_switch::clock;
use harness_switch::config;
use harness_switch::paths::Paths;
use harness_switch_api::api::Api;
use harness_switch_api::server;
use harness_switch_api::settings::{self, Flags};

const USAGE: &str = "\
harness-switch-api serves the usage harness-switch has recorded over a
read-only HTTP API on this machine, in CLIProxyAPI's management shape, so a
tool that takes a CLIProxyAPI base URL and management key can list your
accounts and their quota. It proxies nothing, makes no outbound connection
and never reads inside an account home.

Usage: harness-switch-api [options]

Options (each wins over its [api] key; --config over HARNESS_SWITCH_CONFIG):
  --config FILE               the config file (default: as harness-switch)
  --listen HOST:PORT          a literal loopback address
                              (default 127.0.0.1:8318)
  --management-key-file FILE  a file that holds the management key
  --ui-path PATH              the page to serve at /management.html, or a
                              folder that holds management.html
  -h, --help                  this help

Config file, [api] table (every key is optional):
  [api]
  listen = \"127.0.0.1:8318\"          loopback only; never 0.0.0.0
  management_key_file = \"/path/key\"  preferred: keep it readable by you
  management_key = \"...\"             the key itself, when no file is set
  ui_path = \"/path/management.html\"  a file or folder you place; never
                                     downloaded

Without a key every management route answers 404. Clients send the key as
`Authorization: Bearer <key>` or `X-Management-Key: <key>`.

Endpoints, under /v0/management and /v8/management:
  GET  /auth-files (v8: /credentials)   accounts and their recorded windows
  POST /api-call (v8: /requests/api-call)
                                        a usage read, from recorded state
  GET  /config, /usage-statistics-enabled (v8: /config/observability/
       usage/usage-statistics-enabled), /debug (v0 only),
       /server/server-id (v8 only)
  Other CLIProxyAPI routes answer fixed empty data, 403 (sign-in, download,
  reset, any other api-call), 405 (writes) or 404.
Outside them: GET /healthz and GET /management.html (no key).

Where it reads (the same places and variables as harness-switch):
  HARNESS_SWITCH_CONFIG     the config file
  HARNESS_SWITCH_DATA_DIR   the data folder: the accounts `account add` made
  HARNESS_SWITCH_STATE_DIR  the state folder: recorded usage, server id

Run it as a service (Linux, systemd user unit):
  # ~/.config/systemd/user/harness-switch-api.service
  [Service]
  ExecStart=%h/.local/bin/harness-switch-api
  Restart=on-failure
  [Install]
  WantedBy=default.target
then: systemctl --user enable --now harness-switch-api

More: the \"Usage API\" section of the README in
https://github.com/TogetherWeOwn/harness-switch
";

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
        print!("{USAGE}");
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

#[cfg(test)]
mod tests {
    use super::*;
    use harness_switch::paths::{CONFIG_ENV, DATA_ENV, STATE_ENV};

    #[test]
    fn the_help_names_every_flag_key_and_variable_in_80_columns() {
        let flags: Vec<_> = USAGE
            .lines()
            .filter_map(|line| line.strip_prefix("  --"))
            .filter_map(|rest| rest.split_whitespace().next())
            .map(|name| format!("--{name}"))
            .collect();
        // The four flags `parse` takes; the loop below checks the other direction.
        assert_eq!(
            flags,
            ["--config", "--listen", "--management-key-file", "--ui-path"]
        );
        for flag in flags {
            let parsed = parse(&[OsString::from(&flag), OsString::from("v")]);
            assert!(parsed.is_ok(), "help names `{flag}`, which does not parse");
        }
        // Every [api] key, from the parser's own unknown-field error.
        let file = std::env::temp_dir().join(format!("hs-api-help-{}.toml", std::process::id()));
        std::fs::write(&file, "[api]\nnot_a_key = 1\n").expect("write");
        let error = config::load_file(&file)
            .expect_err("unknown key")
            .to_string();
        let _ = std::fs::remove_file(&file);
        let expected = error.split_once("expected").expect("a list").1;
        let keys: Vec<_> = expected.split('`').skip(1).step_by(2).collect();
        assert!(!keys.is_empty(), "{error}");
        for name in keys.into_iter().chain([CONFIG_ENV, DATA_ENV, STATE_ENV]) {
            assert!(USAGE.contains(name), "help does not name `{name}`");
        }
        for line in USAGE.lines() {
            assert!(line.chars().count() <= 80, "too wide: {line}");
        }
    }
}
