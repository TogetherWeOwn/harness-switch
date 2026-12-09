use std::ffi::OsString;
use std::path::Path;

const SYMLINK_PREFIX: &str = "harness-switch-";

#[derive(Debug, PartialEq)]
pub enum Command {
    Run { cli: String, args: Vec<OsString> },
    Status { cli: Option<String>, json: bool },
    Help,
    Version,
    AccountAdd { cli: String, name: String },
    AccountList { cli: Option<String> },
}

const USAGE: &str = "usage: harness-switch <cli> [args...] | status [<cli>] [--json] | account add <cli> <name> | account list [<cli>] | --help | --version";

pub const HELP: &str = "\
harness-switch starts a harness CLI on the subscription account with the most usage left.

usage:
  harness-switch <cli> [args...]       run the CLI (claude, codex, antigravity); every argument passes through
  harness-switch-<cli> [args...]       the same, through a link named after the CLI
  harness-switch status [<cli>] [--json]
                                       each account's usage, rank and sessions, and the next pick
  harness-switch account add <cli> <name>
                                       add an account and sign it in with the CLI's own login
  harness-switch account list [<cli>]  list the accounts
  harness-switch --help | --version
";

fn text(arg: Option<&OsString>) -> Result<Option<String>, String> {
    arg.map(|arg| {
        arg.to_str()
            .map(str::to_owned)
            .ok_or_else(|| "arguments must be valid UTF-8".to_owned())
    })
    .transpose()
}

fn required(arg: Option<&OsString>) -> Result<String, String> {
    text(arg)?.ok_or_else(|| USAGE.to_owned())
}

fn status(args: &[OsString]) -> Result<Command, String> {
    let mut cli = None;
    let mut json = false;
    for arg in args {
        match text(Some(arg))?.as_deref() {
            Some("--json") => json = true,
            Some(name) if cli.is_none() && !name.starts_with('-') => cli = Some(name.to_owned()),
            _ => return Err(USAGE.to_owned()),
        }
    }
    Ok(Command::Status { cli, json })
}

/// Parses `argv`. A program name of `harness-switch-<cli>` (a symlink) runs `<cli>` with every argument untouched.
pub fn parse(argv: &[OsString]) -> Result<Command, String> {
    let program = argv
        .first()
        .map(Path::new)
        .and_then(|path| path.file_stem())
        .and_then(|stem| stem.to_str())
        .unwrap_or_default();
    let rest = argv.get(1..).unwrap_or_default();
    if let Some(cli) = program.strip_prefix(SYMLINK_PREFIX)
        && !cli.is_empty()
    {
        return Ok(Command::Run {
            cli: cli.to_owned(),
            args: rest.to_vec(),
        });
    }
    match text(rest.first())?.as_deref() {
        None => Err(USAGE.to_owned()),
        Some("--help" | "-h") => Ok(Command::Help),
        Some("--version" | "-V") => Ok(Command::Version),
        Some("status") => status(&rest[1..]),
        Some("account") => match text(rest.get(1))?.as_deref() {
            Some("add") => Ok(Command::AccountAdd {
                cli: required(rest.get(2))?,
                name: required(rest.get(3))?,
            }),
            Some("list") => Ok(Command::AccountList {
                cli: text(rest.get(2))?,
            }),
            _ => Err(USAGE.to_owned()),
        },
        Some(cli) => Ok(Command::Run {
            cli: cli.to_owned(),
            args: rest[1..].to_vec(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn first_argument_names_the_cli_and_the_rest_passes_through() {
        assert_eq!(
            parse(&argv(&["harness-switch", "claude", "-p", "status"])),
            Ok(Command::Run {
                cli: "claude".into(),
                args: argv(&["-p", "status"])
            })
        );
    }

    #[test]
    fn symlink_name_picks_the_cli_and_keeps_every_argument() {
        assert_eq!(
            parse(&argv(&[
                "/usr/bin/harness-switch-claude",
                "status",
                "account"
            ])),
            Ok(Command::Run {
                cli: "claude".into(),
                args: argv(&["status", "account"])
            })
        );
    }

    #[test]
    fn subcommands_parse() {
        assert_eq!(
            parse(&argv(&["harness-switch", "status"])),
            Ok(Command::Status {
                cli: None,
                json: false
            })
        );
        for args in [
            ["harness-switch", "status", "claude", "--json"],
            ["harness-switch", "status", "--json", "claude"],
        ] {
            assert_eq!(
                parse(&argv(&args)),
                Ok(Command::Status {
                    cli: Some("claude".into()),
                    json: true
                })
            );
        }
        assert_eq!(
            parse(&argv(&["harness-switch", "--help"])),
            Ok(Command::Help)
        );
        assert_eq!(
            parse(&argv(&["harness-switch", "--version"])),
            Ok(Command::Version)
        );
        assert_eq!(
            parse(&argv(&[
                "harness-switch",
                "account",
                "add",
                "claude",
                "work"
            ])),
            Ok(Command::AccountAdd {
                cli: "claude".into(),
                name: "work".into()
            })
        );
        assert_eq!(
            parse(&argv(&["harness-switch", "account", "list"])),
            Ok(Command::AccountList { cli: None })
        );
    }

    #[test]
    fn incomplete_commands_are_usage_errors() {
        assert!(parse(&argv(&["harness-switch"])).is_err());
        assert!(parse(&argv(&["harness-switch", "account"])).is_err());
        assert!(parse(&argv(&["harness-switch", "account", "add", "claude"])).is_err());
        assert!(parse(&argv(&["harness-switch", "status", "claude", "codex"])).is_err());
        assert!(parse(&argv(&["harness-switch", "status", "--jsn"])).is_err());
    }
}
