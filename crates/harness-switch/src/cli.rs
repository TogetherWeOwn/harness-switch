use std::ffi::OsString;
use std::path::Path;

use crate::{adapter, help};

const SYMLINK_PREFIX: &str = "harness-switch-";

#[derive(Debug, PartialEq)]
pub enum Command {
    Run {
        cli: String,
        args: Vec<OsString>,
    },
    Status {
        cli: Option<String>,
        json: bool,
    },
    Help(Option<&'static str>),
    Version,
    CheckClaudeWeek,
    AccountAdd {
        cli: String,
        name: String,
    },
    AccountList {
        cli: Option<String>,
    },
    AccountRestore {
        cli: String,
        name: String,
    },
    AccountDisable {
        cli: String,
        name: String,
    },
    AccountEnable {
        cli: String,
        name: String,
    },
    AccountPrefer {
        cli: String,
        name: String,
        expires_at: Option<i64>,
    },
    AccountUnprefer {
        cli: String,
    },
}

const USAGE: &str = "usage: harness-switch <cli> [args...] | check-week claude | status [<cli>] [--json] | account add|disable|enable|restore <cli> <name> | account prefer <cli> <name> [--until <RFC3339>] | account unprefer <cli> | account list [<cli>] | help [<command>] | --version";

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

fn expiry(value: &str) -> Result<i64, String> {
    let invalid = || "--until needs an RFC3339 timestamp with a time zone".to_owned();
    let when = value
        .parse::<toml::value::Datetime>()
        .map_err(|_| invalid())?;
    let second = when.time.and_then(|time| time.second).ok_or_else(invalid)?;
    if when.offset.is_none()
        || second >= 60
        || !matches!(value.as_bytes().get(10), Some(b'T' | b't'))
    {
        return Err(invalid());
    }
    crate::config::unix_seconds(&when).ok_or_else(invalid)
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

fn help_request(rest: &[OsString]) -> Result<Option<Command>, String> {
    let words: Vec<_> = rest.iter().map(|arg| arg.to_str().unwrap_or("")).collect();
    match words.first() {
        Some(&("--help" | "-h")) => Ok(Some(Command::Help(None))),
        Some(&"help") if matches!(words.get(1), None | Some(&("--help" | "-h"))) => {
            Ok(Some(Command::Help(None)))
        }
        Some(&"help") => help::page(&words[1..])
            .map(|page| Some(Command::Help(Some(page))))
            .ok_or_else(|| match adapter::lookup(words[1]) {
                Some(cli) => format!(
                    "`harness-switch {name} --help` is the CLI's own help",
                    name = cli.name
                ),
                None => format!(
                    "no help for `{}`; see harness-switch --help",
                    words[1..].join(" ")
                ),
            }),
        _ if words.iter().any(|word| matches!(*word, "--help" | "-h")) => {
            let leading: Vec<_> = words
                .iter()
                .copied()
                .take_while(|word| !word.starts_with('-'))
                .collect();
            Ok(help::page(&leading).map(|page| Command::Help(Some(page))))
        }
        _ => Ok(None),
    }
}

/// Parses `argv`. A program name of `harness-switch-<cli>`, or the CLI's own name (`agy` for apps that accept only
/// that name), runs `<cli>` with every argument untouched.
pub fn parse(argv: &[OsString]) -> Result<Command, String> {
    let program = argv
        .first()
        .map(Path::new)
        .and_then(|path| path.file_stem())
        .and_then(|stem| stem.to_str())
        .unwrap_or_default();
    let rest = argv.get(1..).unwrap_or_default();
    let cli = program
        .strip_prefix(SYMLINK_PREFIX)
        .or_else(|| adapter::lookup(program).map(|_| program));
    if let Some(cli) = cli
        && !cli.is_empty()
    {
        return Ok(Command::Run {
            cli: cli.to_owned(),
            args: rest.to_vec(),
        });
    }
    if let Some(help) = help_request(rest)? {
        return Ok(help);
    }
    match text(rest.first())?.as_deref() {
        None => Err(USAGE.to_owned()),
        Some("--version" | "-V") => Ok(Command::Version),
        Some("check-week") if rest.len() == 2 && rest[1] == "claude" => {
            Ok(Command::CheckClaudeWeek)
        }
        Some("check-week") => Err(USAGE.to_owned()),
        Some("status") => status(&rest[1..]),
        Some("account") => match text(rest.get(1))?.as_deref() {
            Some("add") => Ok(Command::AccountAdd {
                cli: required(rest.get(2))?,
                name: required(rest.get(3))?,
            }),
            Some("prefer") if rest.len() >= 4 => Ok(Command::AccountPrefer {
                cli: required(rest.get(2))?,
                name: required(rest.get(3))?,
                expires_at: match &rest[4..] {
                    [] => None,
                    [flag, value] if flag == "--until" => {
                        Some(expiry(value.to_str().ok_or(USAGE)?)?)
                    }
                    _ => return Err(USAGE.to_owned()),
                },
            }),
            Some("unprefer") if rest.len() == 3 => Ok(Command::AccountUnprefer {
                cli: required(rest.get(2))?,
            }),
            Some("list") => Ok(Command::AccountList {
                cli: text(rest.get(2))?,
            }),
            Some("restore") => Ok(Command::AccountRestore {
                cli: required(rest.get(2))?,
                name: required(rest.get(3))?,
            }),
            Some("disable") => Ok(Command::AccountDisable {
                cli: required(rest.get(2))?,
                name: required(rest.get(3))?,
            }),
            Some("enable") => Ok(Command::AccountEnable {
                cli: required(rest.get(2))?,
                name: required(rest.get(3))?,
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
        assert_eq!(
            parse(&argv(&["/opt/hs/bin/agy", "acp", "--help"])),
            Ok(Command::Run {
                cli: "agy".into(),
                args: argv(&["acp", "--help"])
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
        assert_eq!(
            parse(&argv(&[
                "harness-switch",
                "account",
                "restore",
                "agy",
                "default"
            ])),
            Ok(Command::AccountRestore {
                cli: "agy".into(),
                name: "default".into()
            })
        );
        assert_eq!(
            parse(&argv(&[
                "harness-switch",
                "account",
                "disable",
                "codex",
                "work"
            ])),
            Ok(Command::AccountDisable {
                cli: "codex".into(),
                name: "work".into()
            })
        );
        assert_eq!(
            parse(&argv(&[
                "harness-switch",
                "account",
                "enable",
                "agy",
                "work"
            ])),
            Ok(Command::AccountEnable {
                cli: "agy".into(),
                name: "work".into()
            })
        );
    }

    #[test]
    fn help_is_answered_for_our_commands_and_passed_through_for_a_cli() {
        for args in [&["--help"][..], &["-h"], &["help"]] {
            let mut full = vec!["harness-switch"];
            full.extend(args);
            assert_eq!(parse(&argv(&full)), Ok(Command::Help(None)));
        }
        let page = |words: &[&str]| help::page(words).map(|page| Command::Help(Some(page)));
        for (args, words) in [
            (&["status", "--help"][..], &["status"][..]),
            (&["status", "claude", "--json", "-h"], &["status"]),
            (&["help", "status"], &["status"]),
            (&["account", "--help"], &["account"]),
            (&["account", "add", "--help"], &["account", "add"]),
            (&["help", "account", "add"], &["account", "add"]),
            (
                &["account", "list", "claude", "--help"],
                &["account", "list"],
            ),
        ] {
            let mut full = vec!["harness-switch"];
            full.extend(args);
            assert_eq!(parse(&argv(&full)).ok(), page(words), "{args:?}");
        }
        assert!(parse(&argv(&["harness-switch", "help", "nope"])).is_err());
        for cli in ["claude", "codex", "antigravity", "agy"] {
            for full in [
                vec!["harness-switch", cli, "--help"],
                vec!["harness-switch", cli, "-p", "hi", "-h"],
            ] {
                assert_eq!(
                    parse(&argv(&full)),
                    Ok(Command::Run {
                        cli: cli.into(),
                        args: argv(&full[2..])
                    })
                );
            }
            let link = format!("harness-switch-{cli}");
            assert_eq!(
                parse(&argv(&[&link, "--help"])),
                Ok(Command::Run {
                    cli: cli.into(),
                    args: argv(&["--help"])
                })
            );
        }
    }

    #[test]
    fn incomplete_commands_are_usage_errors() {
        assert!(parse(&argv(&["harness-switch"])).is_err());
        assert!(parse(&argv(&["harness-switch", "account"])).is_err());
        assert!(parse(&argv(&["harness-switch", "account", "add", "claude"])).is_err());
        assert!(parse(&argv(&["harness-switch", "account", "restore", "agy"])).is_err());
        assert!(parse(&argv(&["harness-switch", "account", "disable", "claude"])).is_err());
        assert!(parse(&argv(&["harness-switch", "account", "enable"])).is_err());
        assert!(parse(&argv(&["harness-switch", "status", "claude", "codex"])).is_err());
        assert!(parse(&argv(&["harness-switch", "status", "--jsn"])).is_err());
    }
}
