use std::ffi::OsString;
use std::path::Path;

use crate::remote::{self, AllowSpec, RemoteCommand, RemoteRunId};
use crate::{adapter, help, sessions};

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
        refresh_usage: Option<String>,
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
    Remote(RemoteCommand),
}

const USAGE: &str = "usage: harness-switch <cli> [args...] | run check|start|next|record|end ... | check-week claude | status [<cli>] [--json] | account add|disable|enable|restore <cli> <name> | account prefer <cli> <name> [--until <RFC3339>] | account unprefer <cli> | account list [<cli>] | help [<command>] | --version";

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

fn next_value<'a>(
    args: &'a [String],
    index: &mut usize,
    flag: &str,
    inline: Option<&'a str>,
) -> Result<&'a str, String> {
    if let Some(value) = inline {
        return Ok(value);
    }
    *index += 1;
    args.get(*index)
        .map(String::as_str)
        .ok_or_else(|| format!("{flag} requires a value"))
}

fn parse_model_flag(value: &str) -> Result<Option<String>, String> {
    if value.is_empty() {
        return Err("--model must not be empty".to_owned());
    }
    Ok(adapter::named_model(value))
}

fn parse_session_flag(value: &str) -> Result<String, String> {
    if !sessions::is_session_id(value) {
        return Err(format!("invalid --session `{value}`: must be a UUID"));
    }
    Ok(value.to_owned())
}

fn parse_ttl_flag(value: &str) -> Result<i64, String> {
    let ttl = value
        .parse::<i64>()
        .map_err(|_| format!("invalid --ttl `{value}`: must be an integer"))?;
    if !(1..=remote::MAX_TTL_SECONDS).contains(&ttl) {
        return Err(format!(
            "--ttl must be between 1 and {} seconds",
            remote::MAX_TTL_SECONDS
        ));
    }
    Ok(ttl)
}

fn parse_step_flag(value: &str) -> Result<u32, String> {
    let step = value
        .parse::<u32>()
        .map_err(|_| format!("invalid --step `{value}`: must be a positive integer"))?;
    if step == 0 {
        return Err("--step must be at least 1".to_owned());
    }
    Ok(step)
}

fn push_allow(allow: &mut Vec<AllowSpec>, value: &str) -> Result<(), String> {
    let spec = AllowSpec::parse(value)?;
    if allow
        .iter()
        .any(|existing| existing.account == spec.account)
    {
        return Err(format!(
            "duplicate --allow account `{}`",
            spec.account.as_str()
        ));
    }
    allow.push(spec);
    Ok(())
}

fn split_flag(arg: &str) -> (&str, Option<&str>) {
    match arg.split_once('=') {
        Some((flag, value)) => (flag, Some(value)),
        None => (arg, None),
    }
}

fn parse_remote(raw: &[OsString]) -> Result<Command, String> {
    let args: Vec<String> = raw
        .iter()
        .map(|arg| {
            arg.to_str()
                .map(str::to_owned)
                .ok_or_else(|| "arguments must be valid UTF-8".to_owned())
        })
        .collect::<Result<_, _>>()?;
    let Some((sub, rest)) = args.split_first() else {
        return Err(USAGE.to_owned());
    };
    let mut positionals: Vec<String> = Vec::new();
    let mut model: Option<Option<String>> = None;
    let mut session: Option<String> = None;
    let mut allow: Vec<AllowSpec> = Vec::new();
    let mut ttl: Option<i64> = None;
    let mut step: Option<u32> = None;
    let mut output: Option<String> = None;
    let mut json = false;

    let allows_selection = matches!(sub.as_str(), "check" | "start" | "next");
    let allows_ttl = matches!(sub.as_str(), "start" | "next");
    let allows_step = sub == "next";
    let allows_output = matches!(sub.as_str(), "next" | "record" | "end");
    if !matches!(sub.as_str(), "check" | "start" | "next" | "record" | "end") {
        return Err(USAGE.to_owned());
    }

    let mut i = 0;
    while i < rest.len() {
        let arg = &rest[i];
        if arg.starts_with("--") {
            let (flag, inline) = split_flag(arg);
            match flag {
                "--json" if inline.is_none() => json = true,
                "--model" if allows_selection => {
                    let value = next_value(rest, &mut i, "--model", inline)?;
                    model = Some(parse_model_flag(value)?);
                }
                "--session" if allows_selection => {
                    let value = next_value(rest, &mut i, "--session", inline)?;
                    session = Some(parse_session_flag(value)?);
                }
                "--allow" if allows_selection => {
                    let value = next_value(rest, &mut i, "--allow", inline)?;
                    push_allow(&mut allow, value)?;
                }
                "--ttl" if allows_ttl => {
                    let value = next_value(rest, &mut i, "--ttl", inline)?;
                    ttl = Some(parse_ttl_flag(value)?);
                }
                "--step" if allows_step => {
                    let value = next_value(rest, &mut i, "--step", inline)?;
                    step = Some(parse_step_flag(value)?);
                }
                "--output" if allows_output => {
                    let value = next_value(rest, &mut i, "--output", inline)?;
                    if value.is_empty() {
                        return Err("--output must not be empty".to_owned());
                    }
                    output = Some(value.to_owned());
                }
                _ => return Err(format!("unknown option `{arg}` for `run {sub}`")),
            }
        } else if arg.starts_with('-') {
            return Err(format!("unknown option `{arg}` for `run {sub}`"));
        } else {
            positionals.push(arg.clone());
        }
        i += 1;
    }

    let cmd = match sub.as_str() {
        "check" => {
            if positionals.len() != 1 {
                return Err("usage: harness-switch run check <cli> [--model <model>] [--session <uuid>] [--allow <acct>[=<places>]]... [--json]".to_owned());
            }
            RemoteCommand::Check {
                cli: positionals.remove(0),
                model: model.flatten(),
                session,
                allow,
                json,
            }
        }
        "start" => {
            if positionals.len() != 2 {
                return Err("usage: harness-switch run start <cli> <run-id> [--model <model>] [--session <uuid>] [--allow <acct>[=<places>]]... [--ttl <seconds>] [--json]".to_owned());
            }
            let cli = positionals.remove(0);
            let run_id = RemoteRunId::parse(&positionals.remove(0))?;
            RemoteCommand::Start {
                cli,
                run_id,
                model: model.flatten(),
                session,
                allow,
                ttl: ttl.unwrap_or(remote::DEFAULT_TTL_SECONDS),
                json,
            }
        }
        "next" => {
            if positionals.len() != 2 {
                return Err("usage: harness-switch run next <cli> <run-id> [--step <n>] [--output <path>] [--model <model>] [--session <uuid>] [--allow <acct>[=<places>]]... [--ttl <seconds>] [--json]".to_owned());
            }
            let cli = positionals.remove(0);
            let run_id = RemoteRunId::parse(&positionals.remove(0))?;
            RemoteCommand::Next {
                cli,
                run_id,
                step,
                output,
                model,
                session,
                allow,
                ttl,
                json,
            }
        }
        "record" => {
            if positionals.len() != 2 {
                return Err(
                    "usage: harness-switch run record <cli> <run-id> [--output <path>] [--json]"
                        .to_owned(),
                );
            }
            let cli = positionals.remove(0);
            let run_id = RemoteRunId::parse(&positionals.remove(0))?;
            RemoteCommand::Record {
                cli,
                run_id,
                output,
                json,
            }
        }
        "end" => {
            if positionals.len() != 2 {
                return Err(
                    "usage: harness-switch run end <cli> <run-id> [--output <path>] [--json]"
                        .to_owned(),
                );
            }
            let cli = positionals.remove(0);
            let run_id = RemoteRunId::parse(&positionals.remove(0))?;
            RemoteCommand::End {
                cli,
                run_id,
                output,
                json,
            }
        }
        _ => return Err(USAGE.to_owned()),
    };
    Ok(Command::Remote(cmd))
}

fn status(args: &[OsString]) -> Result<Command, String> {
    let mut cli = None;
    let mut json = false;
    let mut refresh_usage = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let arg = required(Some(arg))?;
        match split_flag(&arg) {
            ("--json", None) => json = true,
            ("--refresh-usage", value) if refresh_usage.is_none() => {
                let name = match value {
                    Some(value) => Some(value.to_owned()),
                    None => text(args.next())?
                        .filter(|name| !matches!(split_flag(name).0, "--json" | "--refresh-usage")),
                };
                refresh_usage =
                    Some(name.filter(|name| !name.is_empty()).ok_or_else(|| {
                        "--refresh-usage requires a Codex account name".to_owned()
                    })?);
            }
            _ if cli.is_none() && !arg.starts_with('-') => cli = Some(arg),
            _ => return Err(USAGE.to_owned()),
        }
    }
    if refresh_usage.is_some() && cli.as_deref() != Some("codex") {
        return Err("--refresh-usage requires status codex".to_owned());
    }
    Ok(Command::Status {
        cli,
        json,
        refresh_usage,
    })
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
        Some("run") => parse_remote(&rest[1..]),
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
                json: false,
                refresh_usage: None,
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
                    json: true,
                    refresh_usage: None,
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
    fn a_usage_refresh_requires_one_explicit_codex_account() {
        assert_eq!(
            parse(&argv(&[
                "harness-switch",
                "status",
                "--refresh-usage",
                "work",
                "codex",
                "--json"
            ])),
            Ok(Command::Status {
                cli: Some("codex".into()),
                json: true,
                refresh_usage: Some("work".into()),
            }),
        );
        for args in [
            &["--refresh-usage", "work"][..],
            &["claude", "--refresh-usage", "work"],
            &["codex", "--refresh-usage"],
            &["codex", "--refresh-usage", "--json"],
            &["codex", "--refresh-usage="],
            &["codex", "--refresh-usage", "--refresh-usage=work"],
            &[
                "codex",
                "--refresh-usage",
                "work",
                "--refresh-usage",
                "other",
            ],
        ] {
            assert!(parse(&argv(&[&["harness-switch", "status"], args].concat())).is_err());
        }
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

    #[test]
    fn remote_run_commands_parse_and_validate() {
        let sid = "0b8f6a52-3d7e-4a19-8c24-6f1e9d7b5a30";
        assert_eq!(
            parse(&argv(&[
                "harness-switch",
                "run",
                "check",
                "claude",
                "--model",
                "opus",
                "--session",
                sid,
                "--allow",
                "acctA=2",
                "--allow=acctB",
                "--json"
            ])),
            Ok(Command::Remote(RemoteCommand::Check {
                cli: "claude".into(),
                model: Some("opus".into()),
                session: Some(sid.into()),
                allow: vec![
                    AllowSpec::parse("acctA=2").expect("allow"),
                    AllowSpec::parse("acctB").expect("allow"),
                ],
                json: true,
            }))
        );
        assert_eq!(
            parse(&argv(&[
                "harness-switch",
                "run",
                "start",
                "codex",
                "job-1",
                "--model",
                "default",
                "--ttl",
                "120",
            ])),
            Ok(Command::Remote(RemoteCommand::Start {
                cli: "codex".into(),
                run_id: RemoteRunId::parse("job-1").expect("id"),
                model: None,
                session: None,
                allow: Vec::new(),
                ttl: 120,
                json: false,
            }))
        );
        assert_eq!(
            parse(&argv(&[
                "harness-switch",
                "run",
                "next",
                "claude",
                "job-1",
                "--step",
                "1",
                "--output",
                "-",
                "--json",
            ])),
            Ok(Command::Remote(RemoteCommand::Next {
                cli: "claude".into(),
                run_id: RemoteRunId::parse("job-1").expect("id"),
                step: Some(1),
                output: Some("-".into()),
                model: None,
                session: None,
                allow: Vec::new(),
                ttl: None,
                json: true,
            }))
        );
        assert_eq!(
            parse(&argv(&[
                "harness-switch",
                "run",
                "record",
                "claude",
                "job-1",
                "--output",
                "/tmp/out.jsonl",
            ])),
            Ok(Command::Remote(RemoteCommand::Record {
                cli: "claude".into(),
                run_id: RemoteRunId::parse("job-1").expect("id"),
                output: Some("/tmp/out.jsonl".into()),
                json: false,
            }))
        );
        assert_eq!(
            parse(&argv(&[
                "harness-switch",
                "run",
                "end",
                "claude",
                "job-1",
                "--output",
                "-",
                "--json",
            ])),
            Ok(Command::Remote(RemoteCommand::End {
                cli: "claude".into(),
                run_id: RemoteRunId::parse("job-1").expect("id"),
                output: Some("-".into()),
                json: true,
            }))
        );
        // Validation errors at CLI boundary
        for bad in [
            &["harness-switch", "run"][..],
            &["harness-switch", "run", "bogus", "claude"],
            &["harness-switch", "run", "start", "claude", ".bad"],
            &["harness-switch", "run", "start", "claude", "a/b"],
            &[
                "harness-switch",
                "run",
                "start",
                "claude",
                "job-1",
                "--ttl",
                "0",
            ],
            &[
                "harness-switch",
                "run",
                "start",
                "claude",
                "job-1",
                "--ttl",
                "86401",
            ],
            &[
                "harness-switch",
                "run",
                "start",
                "claude",
                "job-1",
                "--session",
                "not-a-uuid",
            ],
            &[
                "harness-switch",
                "run",
                "start",
                "claude",
                "job-1",
                "--allow",
                "a",
                "--allow",
                "a=1",
            ],
            &[
                "harness-switch",
                "run",
                "next",
                "claude",
                "job-1",
                "--step",
                "0",
            ],
            &[
                "harness-switch",
                "run",
                "record",
                "claude",
                "job-1",
                "--ttl",
                "60",
            ],
            &[
                "harness-switch",
                "run",
                "end",
                "claude",
                "job-1",
                "--allow",
                "a",
            ],
        ] {
            assert!(parse(&argv(bad)).is_err(), "{bad:?}");
        }
        // Help pages for run subcommands
        for (args, words) in [
            (&["run", "--help"][..], &["run"][..]),
            (&["run", "check", "--help"], &["run", "check"]),
            (&["run", "start", "--help"], &["run", "start"]),
            (&["run", "next", "--help"], &["run", "next"]),
            (&["run", "record", "--help"], &["run", "record"]),
            (&["run", "end", "--help"], &["run", "end"]),
            (&["help", "run", "next"], &["run", "next"]),
        ] {
            let mut full = vec!["harness-switch"];
            full.extend(args);
            assert_eq!(
                parse(&argv(&full)),
                Ok(Command::Help(help::page(words))),
                "{args:?}"
            );
        }
    }
}
