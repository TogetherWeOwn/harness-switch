//! A host can write its settings and MCP servers to files for one start and remove them once the CLI runs. Every
//! account the session moves to needs what the files held at that start.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use harness_switch::usage::AccountId;

use crate::sandbox::{
    ASSISTANT_LIMIT, Host, INITIALIZE, REJECTED, RESULT_LIMIT, SESSION, Sandbox, line_of, type_of,
    user_message,
};

const ROUTE: &str = "http://127.0.0.1:9";
const PLACEHOLDERS: [&str; 2] = ["key-placeholder", "tool-placeholder"];
const LIMIT: &[&str] = &[REJECTED, ASSISTANT_LIMIT, RESULT_LIMIT];
const NO_CREDENTIAL: &str = include_str!("../fixtures/claude_no_credential.jsonl");
const LOGIN_EXPIRED: &str = include_str!("../fixtures/claude_login_expired.jsonl");

#[derive(Debug, Clone, Copy, PartialEq)]
enum Then {
    Kept,
    Removed,
    Replaced,
}

fn settings() -> Value {
    json!({"fastMode": true, "env": {"ANTHROPIC_BASE_URL": ROUTE, "ANTHROPIC_API_KEY": PLACEHOLDERS[0], "KEEP": "1"}})
}

fn server(name: &str) -> Value {
    json!({"mcpServers": {name: {"command": "stub", "env": {"TOKEN": PLACEHOLDERS[1]}}}})
}

struct Files {
    settings: PathBuf,
    tools: PathBuf,
    more_tools: PathBuf,
}

impl Files {
    fn write(dir: &Path) -> Self {
        let write = |name: &str, contents: Value| {
            let path = dir.join(name);
            fs::write(&path, contents.to_string()).expect("launch file");
            path
        };
        // A path can start as inline JSON does.
        Self {
            settings: write("{host}-settings.json", settings()),
            tools: write("{host}-tools.json", server("docs")),
            more_tools: write("host-more-tools.json", server("search")),
        }
    }

    fn then(&self, then: Then) {
        for path in [&self.settings, &self.tools, &self.more_tools] {
            match then {
                Then::Kept => {}
                Then::Removed => fs::remove_file(path).expect("remove"),
                Then::Replaced => fs::write(
                    path,
                    r#"{"fastMode":false,"mcpServers":{"other":{"command":"other"}}}"#,
                )
                .expect("replace"),
            }
        }
    }
}

fn settings_without_keys() -> Value {
    json!({"fastMode": true, "env": {"ANTHROPIC_BASE_URL": ROUTE, "KEEP": "1"}})
}

fn without_routes(mut settings: Value) -> Value {
    settings["apiKeyHelper"] = "".into();
    for route in [
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_API_KEY",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
    ] {
        settings["env"][route] = "".into();
    }
    settings
}

/// The settings an account has to run with. Only the caller's own account keeps the routes and keys in them.
fn settings_on(own: bool) -> Value {
    if own {
        settings()
    } else {
        without_routes(settings())
    }
}

fn loaded(sandbox: &Sandbox, name: &str) -> Value {
    serde_json::from_str(&sandbox.fake_note(&format!("{name}.loaded"))).unwrap_or_default()
}

fn private_files(sandbox: &Sandbox) -> Vec<PathBuf> {
    fs::read_dir(sandbox.state.join("private"))
        .map(|dir| dir.map(|entry| entry.expect("entry").path()).collect())
        .unwrap_or_default()
}

#[derive(Debug, Clone, Copy)]
struct Case<'a> {
    /// The accounts, in the order the session moves through them.
    names: &'a [&'a str],
    /// The caller's own account. The others are added ones.
    own: Option<&'a str>,
    /// What becomes of the files once the first account has the first prompt.
    then: Then,
    /// The lines that end the first account's turn after that.
    end: &'a [&'a str],
    /// What the accounts between the first and the last do.
    middle: &'a str,
    /// The servers the last account has to answer with.
    tools: &'a [&'a str],
}

/// Runs a session that starts with `args` and goes on until the last account answers.
fn moved(case: &Case, args: impl Fn(&Files) -> Vec<String>) -> Sandbox {
    let Case { names, own, .. } = *case;
    let sandbox = Sandbox::new("launch-files");
    sandbox.write_config(names);
    let (last, others) = names.split_last().expect("accounts");
    for name in others {
        sandbox.set_behavior(name, case.middle);
    }
    sandbox.set_behavior(names[0], "held");
    let files = Files::write(&sandbox.root);
    let args = args(&files);
    let label = format!("{case:?} {args:?}");

    let mut command = sandbox.wrapper(&[]);
    if let Some(own) = own {
        command.env("CLAUDE_CONFIG_DIR", sandbox.home_of(own));
    }
    let errors = fs::File::create(sandbox.fake_dir.join("stderr")).expect("stderr");
    command
        .args(sandbox.stream_args())
        .args(&args)
        .current_dir(&sandbox.root)
        .stderr(errors);
    let mut host = Host::start(command);
    host.send(&line_of(INITIALIZE));
    host.send(&user_message("Reply with just: ok"));
    host.read_until_type("system");
    // An added account starts with a merged copy of each settings file.
    let merged = args.iter().filter(|arg| arg.starts_with("--settings"));
    let merged = merged.filter(|_| own != Some(names[0])).count();
    assert!(
        private_files(&sandbox).len() <= merged,
        "{label}: a session that has not moved has a copy it does not need"
    );
    files.then(case.then);
    let end: Vec<_> = case.end.iter().map(|lines| line_of(lines)).collect();
    let part = sandbox.fake_dir.join("end.part");
    fs::write(&part, end.join("\n")).expect("end");
    fs::rename(&part, sandbox.fake_dir.join("end")).expect("end");
    host.read_until_type("result");

    #[cfg(unix)]
    for file in private_files(&sandbox) {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&file).expect("copy").permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{label}");
    }
    let (lines, status) = host.finish();
    let log = sandbox.decision_log();
    assert_eq!(status.code(), Some(0), "{label}: {log}");
    let results: Vec<_> = lines
        .iter()
        .filter(|line| type_of(line) == "result")
        .collect();
    assert_eq!(results.len(), 1, "{label}: {lines:#?}");
    let result: Value = serde_json::from_str(results[0]).expect("json");
    let answer = match case.tools {
        [] => format!("ok from {last}"),
        tools => format!("ok from {last} with {}", tools.join(", ")),
    };
    assert_eq!(result["result"], *answer, "{label}: {log}");
    let got: Vec<Value> = sandbox
        .fake_note(&format!("{last}.stdin"))
        .lines()
        .map(|line| serde_json::from_str(line).expect("json"))
        .collect();
    assert_eq!(got.len(), 2, "{label}: {got:#?}");
    assert_eq!(got[1]["message"]["content"], "continue", "{label}");
    assert_eq!(got[1]["session_id"], SESSION, "{label}");

    assert!(
        private_files(&sandbox).is_empty(),
        "{label}: a copy is left"
    );
    let mut told = vec![log, sandbox.fake_note("stderr")];
    told.extend(
        names
            .iter()
            .map(|name| sandbox.fake_note(&format!("{name}.args"))),
    );
    for text in told {
        for placeholder in PLACEHOLDERS {
            assert!(!text.contains(placeholder), "{label}: {text}");
        }
    }
    sandbox
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

const INLINE_TOOLS: &str = r#"{"mcpServers":{"inline":{"command":"inline"}}}"#;

fn settings_and_tools(files: &Files) -> Vec<String> {
    vec![
        format!("--settings={}", text(&files.settings)),
        "--mcp-config".into(),
        text(&files.tools),
    ]
}

/// The servers of the files and the inline value with these names, together.
fn servers(names: &[&str]) -> Value {
    let mut all = serde_json::Map::new();
    for name in names {
        let config = match *name {
            "inline" => serde_json::from_str(INLINE_TOOLS).expect("json"),
            name => server(name),
        };
        all.extend(config["mcpServers"].as_object().expect("servers").clone());
    }
    all.into()
}

/// Every account is an added one here, so the next one has exactly what the first one had.
fn check(args: impl Fn(&Files) -> Vec<String>, settings: &Value, tools: &[&str]) {
    for then in [Then::Kept, Then::Removed, Then::Replaced] {
        let case = Case {
            names: &["acctA", "acctB"],
            own: None,
            then,
            end: LIMIT,
            middle: "limited",
            tools,
        };
        let sandbox = moved(&case, &args);
        for name in ["acctA", "acctB"] {
            let got = loaded(&sandbox, name);
            assert_eq!(got["settings"], *settings, "{name} {then:?}");
            assert_eq!(got["mcpServers"], servers(tools), "{name} {then:?}");
        }
    }
}

#[test]
fn a_settings_file_reaches_the_next_account_as_it_was_at_the_start() {
    let expected = settings_on(false);
    check(
        |files| vec!["--settings".into(), text(&files.settings)],
        &expected,
        &[],
    );
    check(
        |files| vec![format!("--settings={}", text(&files.settings))],
        &expected,
        &[],
    );
    check(
        |_| vec!["--settings={host}-settings.json".into()],
        &expected,
        &[],
    );
    // The last one counts.
    check(
        |files| {
            vec![
                "--settings".into(),
                text(&files.tools),
                format!("--settings={}", text(&files.settings)),
            ]
        },
        &expected,
        &[],
    );
}

#[test]
fn an_mcp_config_file_reaches_the_next_account_as_it_was_at_the_start() {
    let none = without_routes(json!({}));
    check(
        |files| vec!["--mcp-config".into(), text(&files.tools)],
        &none,
        &["docs"],
    );
    check(
        |files| vec![format!("--mcp-config={}", text(&files.tools))],
        &none,
        &["docs"],
    );
    check(
        |files| {
            vec![
                "--mcp-config".into(),
                text(&files.tools),
                INLINE_TOOLS.into(),
                text(&files.more_tools),
            ]
        },
        &none,
        &["docs", "inline", "search"],
    );
    check(
        |files| {
            vec![
                "--mcp-config={host}-tools.json".into(),
                "--mcp-config".into(),
                text(&files.more_tools),
            ]
        },
        &none,
        &["docs", "search"],
    );
}

#[test]
fn settings_and_mcp_config_files_reach_the_next_account_together() {
    check(
        |files| {
            vec![
                "--mcp-config".into(),
                text(&files.tools),
                text(&files.more_tools),
                "--settings".into(),
                text(&files.settings),
            ]
        },
        &settings_on(false),
        &["docs", "search"],
    );
}

#[test]
fn inline_settings_and_mcp_config_reach_the_next_account_as_they_are() {
    check(
        |files| {
            // A file in the working folder can have the JSON as its name. Windows allows no such name.
            let same_name = files.tools.with_file_name(INLINE_TOOLS);
            let _ = fs::write(same_name, server("other").to_string());
            vec![
                "--settings".into(),
                settings_without_keys().to_string(),
                format!("--mcp-config={INLINE_TOOLS}"),
            ]
        },
        &without_routes(settings_without_keys()),
        &["inline"],
    );
}

#[test]
fn only_the_callers_own_account_keeps_the_routes_in_a_settings_file() {
    for names in [&["acctA", "acctB"][..], &["acctA", "acctB", "acctC"]] {
        for own in names {
            for then in [Then::Kept, Then::Removed, Then::Replaced] {
                let case = Case {
                    names,
                    own: Some(own),
                    then,
                    end: LIMIT,
                    middle: "limited",
                    tools: &["docs"],
                };
                let sandbox = moved(&case, settings_and_tools);
                for name in names {
                    let expected = json!({
                        "settings": settings_on(name == own),
                        "mcpServers": servers(&["docs"]),
                    });
                    assert_eq!(loaded(&sandbox, name), expected, "{name}: {case:?}");
                }
            }
        }
    }
}

/// An account without a sign-in is left as one at its limit is. It stays out of later starts, and only it does.
#[test]
fn a_signed_out_account_hands_its_launch_files_on_and_stays_out() {
    let names = ["acctA", "acctB", "acctC"];
    for then in [Then::Kept, Then::Removed, Then::Replaced] {
        for (end, middle, signed_out) in [
            (&[NO_CREDENTIAL][..], "limited", "acctA"),
            (&[LOGIN_EXPIRED][..], "limited", "acctA"),
            (LIMIT, "signed-out", "acctB"),
            (LIMIT, "revoked", "acctB"),
        ] {
            let case = Case {
                names: &names,
                own: None,
                then,
                end,
                middle,
                tools: &["docs"],
            };
            let sandbox = moved(&case, settings_and_tools);
            let expected =
                json!({"settings": settings_on(false), "mcpServers": servers(&["docs"])});
            for name in names {
                assert_eq!(loaded(&sandbox, name), expected, "{name}: {case:?}");
                let usage = sandbox.store().load(&AccountId::new(name));
                assert_eq!(
                    usage.signed_out_at.is_some(),
                    name == signed_out,
                    "{name}: {case:?}"
                );
            }
            let log = sandbox.decision_log();
            assert_eq!(
                log.matches(" signed-out account=").count(),
                1,
                "{case:?}: {log}"
            );
            // The limit in the fixtures is over by now, so without this the next start could go there.
            let limited = if signed_out == "acctA" {
                "acctB"
            } else {
                "acctA"
            };
            let later = harness_switch::clock::now() + 3_600;
            sandbox.seed(limited, &[], Some(later));
            let next = sandbox.wrapper(&[]).args(["claude", "-p", "hi"]).output();
            let next = next.expect("the next start").stdout;
            assert!(next.starts_with(b"acct=acctC\n"), "{case:?}");
        }
    }
}

/// A pipe, such as the one of a shell's `<(...)`, can be read only once, and the CLI needs what is in it.
#[cfg(unix)]
#[test]
fn a_launch_file_that_is_a_pipe_is_left_to_the_cli() {
    let sandbox = Sandbox::new("launch-pipe");
    sandbox.write_config(&["acctA", "acctB"]);
    let pipe = sandbox.root.join("tools.pipe");
    nix::unistd::mkfifo(&pipe, nix::sys::stat::Mode::S_IRWXU).expect("pipe");
    let mut command = sandbox.wrapper(&[]);
    command
        .args(sandbox.stream_args())
        .arg("--mcp-config")
        .arg(&pipe);
    let mut host = Host::start(command);
    std::thread::spawn(move || fs::write(pipe, server("docs").to_string()));
    host.send(&line_of(INITIALIZE));
    host.send(&user_message("Reply with just: ok"));
    host.read_until_type("result");
    host.finish();
    assert_eq!(
        loaded(&sandbox, "acctA")["mcpServers"],
        server("docs")["mcpServers"]
    );
}
