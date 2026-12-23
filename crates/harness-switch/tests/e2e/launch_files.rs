//! A host can write its settings and MCP servers to files for one start and remove them once the CLI runs. Every
//! account the session moves to needs what the files held at that start.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::sandbox::{Host, INITIALIZE, SESSION, Sandbox, line_of, type_of, user_message};

const ROUTE: &str = "http://127.0.0.1:9";
const SECRETS: [&str; 2] = ["key-placeholder", "tool-placeholder"];

#[derive(Debug, Clone, Copy, PartialEq)]
enum Then {
    Kept,
    Removed,
    Replaced,
}

fn settings() -> Value {
    json!({"fastMode": true, "env": {"ANTHROPIC_BASE_URL": ROUTE, "ANTHROPIC_API_KEY": SECRETS[0], "KEEP": "1"}})
}

fn server(name: &str) -> Value {
    json!({"mcpServers": {name: {"command": "stub", "env": {"TOKEN": SECRETS[1]}}}})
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
        Self {
            settings: write("host-settings.json", settings()),
            tools: write("host-tools.json", server("docs")),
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

fn settings_without_secrets() -> Value {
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

fn loaded(sandbox: &Sandbox, account: &str) -> Value {
    serde_json::from_str(&sandbox.fake_note(&format!("{account}.loaded"))).unwrap_or_default()
}

fn private_files(sandbox: &Sandbox) -> Vec<PathBuf> {
    fs::read_dir(sandbox.state.join("private"))
        .map(|dir| dir.map(|entry| entry.expect("entry").path()).collect())
        .unwrap_or_default()
}

/// Starts a session on the first of `accounts` with `args`, does `then` to the files once the CLI has the first prompt,
/// and lets every account but the last hit its limit. `own` is the caller's own account. The others are added ones.
fn moved(
    accounts: &[&str],
    own: Option<&str>,
    args: impl Fn(&Files) -> Vec<String>,
    then: Then,
) -> Sandbox {
    let sandbox = Sandbox::new("launch-files");
    sandbox.write_config(accounts);
    let (last, limited) = accounts.split_last().expect("accounts");
    for account in limited {
        sandbox.set_behavior(account, "limited");
    }
    sandbox.set_behavior(accounts[0], "held");
    let files = Files::write(&sandbox.root);
    let args = args(&files);
    let case = format!("{accounts:?} own={own:?} {args:?} {then:?}");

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
    let merged = merged.filter(|_| own != Some(accounts[0])).count();
    assert!(
        private_files(&sandbox).len() <= merged,
        "{case}: a session that has not moved has a copy it does not need"
    );
    files.then(then);
    fs::write(sandbox.fake_dir.join("limit"), "").expect("limit");
    host.read_until_type("result");

    #[cfg(unix)]
    for file in private_files(&sandbox) {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&file).expect("copy").permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{case}");
    }
    let (lines, status) = host.finish();
    let log = sandbox.decision_log();
    assert_eq!(status.code(), Some(0), "{case}: {log}");
    let results: Vec<_> = lines
        .iter()
        .filter(|line| type_of(line) == "result")
        .collect();
    assert_eq!(results.len(), 1, "{case}: {lines:#?}");
    assert!(
        results[0].contains(&format!("ok from {last}")),
        "{case}: {results:?}\n{log}\n{}",
        sandbox.fake_note("stderr")
    );
    let got: Vec<Value> = sandbox
        .fake_note(&format!("{last}.stdin"))
        .lines()
        .map(|line| serde_json::from_str(line).expect("json"))
        .collect();
    assert_eq!(got.len(), 2, "{case}: {got:#?}");
    assert_eq!(got[1]["message"]["content"], "continue", "{case}");
    assert_eq!(got[1]["session_id"], SESSION, "{case}");

    assert!(private_files(&sandbox).is_empty(), "{case}: a copy is left");
    let mut told = vec![log, sandbox.fake_note("stderr")];
    told.extend(
        accounts
            .iter()
            .map(|name| sandbox.fake_note(&format!("{name}.args"))),
    );
    for text in told {
        for secret in SECRETS {
            assert!(!text.contains(secret), "{case}: {secret} in {text}");
        }
    }
    sandbox
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

const INLINE_TOOLS: &str = r#"{"mcpServers":{"inline":{"command":"inline"}}}"#;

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
fn check(args: impl Fn(&Files) -> Vec<String>, settings: &Value, servers: &Value) {
    for then in [Then::Kept, Then::Removed, Then::Replaced] {
        let sandbox = moved(&["acctA", "acctB"], None, &args, then);
        for account in ["acctA", "acctB"] {
            let got = loaded(&sandbox, account);
            assert_eq!(got["settings"], *settings, "{account} {then:?}");
            assert_eq!(got["mcpServers"], *servers, "{account} {then:?}");
        }
    }
}

#[test]
fn a_settings_file_reaches_the_next_account_as_it_was_at_the_start() {
    let expected = settings_on(false);
    check(
        |files| vec!["--settings".into(), text(&files.settings)],
        &expected,
        &servers(&[]),
    );
    check(
        |files| vec![format!("--settings={}", text(&files.settings))],
        &expected,
        &servers(&[]),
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
        &servers(&[]),
    );
}

#[test]
fn an_mcp_config_file_reaches_the_next_account_as_it_was_at_the_start() {
    let none = without_routes(json!({}));
    check(
        |files| vec!["--mcp-config".into(), text(&files.tools)],
        &none,
        &servers(&["docs"]),
    );
    check(
        |files| vec![format!("--mcp-config={}", text(&files.tools))],
        &none,
        &servers(&["docs"]),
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
        &servers(&["docs", "inline", "search"]),
    );
    check(
        |files| {
            vec![
                "--mcp-config=host-tools.json".into(),
                "--mcp-config".into(),
                text(&files.more_tools),
            ]
        },
        &none,
        &servers(&["docs", "search"]),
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
        &servers(&["docs", "search"]),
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
                settings_without_secrets().to_string(),
                format!("--mcp-config={INLINE_TOOLS}"),
            ]
        },
        &without_routes(settings_without_secrets()),
        &servers(&["inline"]),
    );
}

#[test]
fn only_the_callers_own_account_keeps_the_routes_in_a_settings_file() {
    let both = |files: &Files| {
        vec![
            format!("--settings={}", text(&files.settings)),
            "--mcp-config".into(),
            text(&files.tools),
        ]
    };
    for accounts in [&["acctA", "acctB"][..], &["acctA", "acctB", "acctC"]] {
        for own in accounts {
            for then in [Then::Kept, Then::Removed, Then::Replaced] {
                let sandbox = moved(accounts, Some(own), both, then);
                for account in accounts {
                    let expected = json!({
                        "settings": settings_on(account == own),
                        "mcpServers": servers(&["docs"]),
                    });
                    let case = format!("{account} of {accounts:?} own={own} {then:?}");
                    assert_eq!(loaded(&sandbox, account), expected, "{case}");
                }
            }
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
