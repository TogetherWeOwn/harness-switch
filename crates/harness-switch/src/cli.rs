use std::ffi::OsString;
use std::path::Path;

const SYMLINK_PREFIX: &str = "harness-switch-";

#[derive(Debug, PartialEq)]
pub enum Command {
    Run { cli: String, args: Vec<OsString> },
    Status { cli: Option<String> },
    AccountAdd { cli: String, name: String },
    AccountList { cli: Option<String> },
}

const USAGE: &str = "usage: harness-switch <cli> [args...] | status [<cli>] | account add <cli> <name> | account list [<cli>]";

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
        Some("status") => Ok(Command::Status {
            cli: text(rest.get(1))?,
        }),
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
            Ok(Command::Status { cli: None })
        );
        assert_eq!(
            parse(&argv(&["harness-switch", "status", "claude"])),
            Ok(Command::Status {
                cli: Some("claude".into())
            })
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
    }
}
