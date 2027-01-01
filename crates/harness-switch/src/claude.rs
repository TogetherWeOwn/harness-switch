pub(crate) mod check_week;

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use serde::Deserialize;
use serde_json::value::RawValue;

use crate::adapter::{
    Adapter, Cancels, Check, Choice, HomeVia, IsPrompt, Opens, Replay, SignIn, Signal, Switching,
    model_arg, named_model,
};
use crate::clock::{self, MONTHS};
use crate::plan_usage;
use crate::private::{self, LaunchFile};
use crate::proc::{self, Output};
use crate::rank;
use crate::rewrite::{
    LazyView, Line, View, entries, field, items, number_field, string, string_field,
};
use crate::usage::{OpenWeek, Quota, UsageUpdate, Window};

pub static ADAPTER: Adapter = Adapter {
    name: "claude",
    program: "claude",
    home: HomeVia::Custom(point_at_home),
    route_env: &[
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_API_KEY",
        TOKEN_ENV,
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
        SIGN_IN_ENV,
    ],
    home_env: Some("CLAUDE_CONFIG_DIR"),
    builtin_home,
    shared_dirs: &[],
    caller_config: &[],
    // Checked against `claude --help`: 2.1.x has the `auth` command with a `login` subcommand.
    login_args: &["auth", "login"],
    account_free,
    supervise,
    settings_decide,
    session_id_arg,
    prompts,
    model_arg,
    quota: |_| Quota::Main,
    shows_usage: |_| false,
    classify,
    served,
    one_shot: |args| prints(args, true),
    rewrite,
    switching: Some(Switching {
        moves,
        continues,
        forks: |args| args.iter().any(|arg| arg == "--fork-session"),
        resume_args,
        launch_files,
        // `moves` takes only starts with `--input-format stream-json`.
        driven: |_| true,
        continue_line: Some(continue_line),
        replay,
        shown: |_| None,
        new_id: |_, number| format!("harness-switch-{number}"),
        with_id,
        // Its questions name no request of the host.
        with_about: |_, _| None,
        dismissed: |_| Vec::new(),
        withdrawn,
        reopen: |line, _| line.to_vec(),
        chosen_model,
        unanswered,
        // `replay` names no request that one cancels.
        cancelled: |_, _| Vec::new(),
    }),
    check: Check {
        args: &["auth", "status"],
        stdin: "",
        reports_usage: false,
        sign_in,
    },
    // `initialize` lists every model for an account whose plan has ended too.
    models: None,
    last_turn: None,
};

/// `claude auth status` finds no sign-in either once a refresh was refused for good, because Claude Code then clears it.
fn sign_in(output: &Output) -> Option<SignIn> {
    let status: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    match status["loggedIn"].as_bool()? {
        true => Some(SignIn::Works),
        false => Some(SignIn::Gone),
    }
}

/// T3 Code reads the update channel from the caller's own config folder, so `update` must run with that folder too.
fn account_free(args: &[OsString]) -> bool {
    matches!(
        args.first().and_then(|arg| arg.to_str()),
        Some("update" | "upgrade" | "--version" | "-v")
    )
}

fn builtin_home() -> Option<PathBuf> {
    std::env::home_dir().map(|home| home.join(".claude"))
}

/// Where Claude Code 2.1.144 and newer look for the sign-in only: the folder of its sign-in file and the name of
/// its macOS keychain entry. Everything else still comes from `CLAUDE_CONFIG_DIR` or `~/.claude`.
const SIGN_IN_ENV: &str = "CLAUDE_SECURESTORAGE_CONFIG_DIR";
pub(crate) const TOKEN_ENV: &str = "CLAUDE_CODE_OAUTH_TOKEN";
const SIGN_IN_SINCE: (u32, u32, u32) = (2, 1, 144);
const VERSION_WAIT: Duration = Duration::from_secs(10);

fn is_default_home(home: &Path) -> bool {
    let canonical =
        |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    ADAPTER
        .default_home()
        .is_some_and(|default| canonical(&default) == canonical(home))
}

#[cfg(unix)]
fn token_file(path: &Path) -> io::Result<std::fs::File> {
    use nix::fcntl::OFlag;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    // Check the file we will read. A link must fail and a pipe must not keep the start waiting.
    let file = std::fs::File::options()
        .read(true)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_NOCTTY).bits())
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.mode() & 0o477 != 0o400 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(file)
}

#[cfg(not(unix))]
fn token_file(path: &Path) -> io::Result<std::fs::File> {
    // Without a way to verify owner-only access, refuse any existing setup-token.
    std::fs::symlink_metadata(path)?;
    Err(io::ErrorKind::Unsupported.into())
}

/// Only the command gets the key. Its settings need to know whether to leave that variable alone.
fn use_setup_token(command: &mut Command, home: &Path) -> Result<bool, String> {
    let path = home.join("setup-token");
    let account = home.file_name().unwrap_or_default().to_string_lossy();
    let refused = || {
        format!(
            "account {account} needs a private, regular setup-token file with one key on one line"
        )
    };
    let file = match token_file(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) if error.kind() == io::ErrorKind::Unsupported => {
            return Err(format!(
                "cannot verify owner-only access to setup-token for account {account}"
            ));
        }
        Err(_) => return Err(refused()),
    };
    let text = io::read_to_string(file).map_err(|_| refused())?;
    let mut lines = text.lines();
    let token = lines.next().ok_or_else(refused)?;
    if token.trim().is_empty() || token.contains(['\r', '\0']) || lines.next().is_some() {
        return Err(refused());
    }
    command.env(TOKEN_ENV, token);
    Ok(true)
}

// Shared settings override the process environment. Putting the key in
// --settings would expose it in the command line or a merged settings file.
fn check_token_settings(path: &Path) -> Result<(), String> {
    let unreadable = || format!("cannot verify Claude settings in {}", path.display());
    let mut options = std::fs::File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::fcntl::OFlag::O_NONBLOCK.bits());
    }
    let file = match options.open(path) {
        Ok(file) if file.metadata().is_ok_and(|meta| meta.is_file()) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        _ => return Err(unreadable()),
    };
    let settings: serde_json::Value =
        serde_json::from_reader(io::BufReader::new(file)).map_err(|_| unreadable())?;
    if settings["env"]
        .as_object()
        .is_some_and(|env| env.keys().any(|key| key.eq_ignore_ascii_case(TOKEN_ENV)))
    {
        return Err(format!(
            "remove {TOKEN_ENV} from {} to use setup-token",
            path.display()
        ));
    }
    Ok(())
}

fn point_at_home(command: &mut Command, home: &Path, args: &[OsString]) -> Result<(), String> {
    if is_default_home(home) {
        command.args(args);
        return Ok(());
    }
    sign_in_env_works(command.get_program())?;
    let has_token = use_setup_token(command, home)?;
    if has_token && args == ["auth", "status"] {
        // Refresh checks the account itself before the caller's launch flags
        // are available. Keep user and project settings out of this check.
        command.arg("--setting-sources").arg("");
    } else if has_token {
        let mut sources = None;
        // Claude consumes a required option value even when it looks like a
        // flag. A literal prompt must not disable validation of user settings.
        const TAKES_VALUE: &[&str] = &[
            "--add-dir",
            "--agent",
            "--agents",
            "--allowedTools",
            "--allowed-tools",
            "--append-system-prompt",
            "--append-system-prompt-file",
            "--autocompact",
            "--betas",
            "--debug-file",
            "--disallowedTools",
            "--disallowed-tools",
            "--effort",
            "--environment",
            "--fallback-model",
            "--file",
            "--input-format",
            "--json-schema",
            "--max-budget-usd",
            "--mcp-config",
            "--model",
            "-n",
            "--name",
            "--output-format",
            "--permission-mode",
            "--permission-prompts",
            "--plugin-dir",
            "--plugin-url",
            "--remote-control-session-name-prefix",
            "--session-id",
            "--settings",
            "--system-prompt",
            "--system-prompt-file",
            "--system-prompt-snapshot",
            "--tools",
        ];
        let mut flags = args.iter();
        while let Some(arg) = flags.next() {
            if arg == "--" {
                break;
            }
            if arg.to_str().is_some_and(|s| TAKES_VALUE.contains(&s)) {
                flags.next();
            } else if arg == "--setting-sources" {
                sources = flags.next().and_then(|value| value.to_str());
            } else if let Some(value) = arg
                .to_str()
                .and_then(|s| s.strip_prefix("--setting-sources="))
            {
                sources = Some(value);
            }
        }
        let enabled =
            |name: &str| sources.is_none_or(|list| list.split(',').any(|s| s.trim() == name));

        if enabled("user")
            && let Some(config) = ADAPTER.default_home()
        {
            check_token_settings(&config.join("settings.json"))?;
        }
        let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
        // An arbitrary parent (especially $HOME) is not a project settings
        // source. Check the launch directory and the enclosing repository.
        let root = cwd.ancestors().find(|dir| dir.join(".git").exists());
        for dir in std::iter::once(cwd.as_path()).chain(root.filter(|dir| *dir != cwd)) {
            for (source, name) in [
                ("project", "settings.json"),
                ("local", "settings.local.json"),
            ] {
                if source == "project" && is_default_home(&dir.join(".claude")) {
                    continue;
                }
                if enabled(source) {
                    check_token_settings(&dir.join(".claude").join(name))?;
                }
            }
        }
    }
    command
        .env(SIGN_IN_ENV, home)
        .args(without_routes(args, has_token)?);
    Ok(())
}

/// Claude Code does not merge a repeated `--settings`: the last one wins. So the empty routes lead the arguments
/// and are merged into every settings object the caller passes, inline or in a file. Without Claude Code's option
/// table a `--settings` token might be another flag's value, so each one is checked, and a value that is neither is
/// refused. A trailing `--settings` passes, as Claude Code itself rejects it.
fn without_routes(args: &[OsString], has_token: bool) -> Result<Vec<OsString>, String> {
    let mut routed = vec![
        "--settings".into(),
        unrouted(serde_json::Map::new(), has_token).into(),
    ];
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let bytes = arg.as_encoded_bytes();
        if bytes == b"--settings" {
            routed.push(arg.clone());
            if let Some(value) = rest.next() {
                routed.push(merged(value.to_str(), has_token)?.into());
            }
        } else if bytes.starts_with(b"--settings=") {
            let value = arg
                .to_str()
                .and_then(|text| text.strip_prefix("--settings="));
            routed.push(format!("--settings={}", merged(value, has_token)?).into());
        } else {
            routed.push(arg.clone());
        }
    }
    Ok(routed)
}

fn merged(value: Option<&str>, has_token: bool) -> Result<String, String> {
    const REFUSED: &str = "on an added Claude Code account, `--settings` must be a JSON object, inline or in a \
                           readable file, so harness-switch can turn off the routes and keys in it";
    let value = value.ok_or(REFUSED)?;
    if let Ok(inline) = serde_json::from_str::<serde_json::Value>(value) {
        return match inline {
            serde_json::Value::Object(settings) => Ok(unrouted(settings, has_token)),
            _ => Err(REFUSED.to_owned()),
        };
    }
    let Some(serde_json::Value::Object(settings)) = std::fs::read_to_string(value)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
    else {
        return Err(REFUSED.to_owned());
    };
    let copy = private::write(unrouted(settings, has_token).as_bytes())
        .map_err(|error| format!("cannot write the merged --settings file: {error}"))?;
    Ok(copy.to_string_lossy().into_owned())
}

/// Settings `env` and `apiKeyHelper` override the process environment, so the caller's settings could send the
/// account's sign-in elsewhere or swap it for a key. `--settings` outranks user, project and local settings, and an
/// empty value turns a route off. It must come before a subcommand.
fn unrouted(mut settings: serde_json::Map<String, serde_json::Value>, has_token: bool) -> String {
    settings.insert("apiKeyHelper".into(), "".into());
    let env = settings
        .entry("env")
        .or_insert_with(|| serde_json::json!({}));
    if !env.is_object() {
        *env = serde_json::json!({});
    }
    if let Some(env) = env.as_object_mut() {
        let routes: Vec<&str> = ADAPTER
            .route_env
            .iter()
            .copied()
            .filter(|name| *name != SIGN_IN_ENV)
            .collect();
        // Claude Code reads env names case-insensitively, as Windows does.
        env.retain(|name, _| !routes.contains(&name.to_uppercase().as_str()));
        for name in routes {
            // Even an empty value would override the key on the command.
            if name != TOKEN_ENV || !has_token {
                env.insert(name.into(), "".into());
            }
        }
    }
    serde_json::Value::Object(settings).to_string()
}

/// An older CLI ignores the variable and would run every account on the caller's own sign-in.
fn sign_in_env_works(program: &OsStr) -> Result<(), String> {
    static VERDICT: OnceLock<Result<(), String>> = OnceLock::new();
    VERDICT
        .get_or_init(|| {
            let mut command = Command::new(program);
            command.env_remove(TOKEN_ENV).arg("--version");
            let stdout = proc::stdout_within(&command, VERSION_WAIT).ok_or_else(|| {
                format!("{} --version did not answer", Path::new(program).display())
            })?;
            let text = String::from_utf8_lossy(&stdout);
            match version(&text) {
                Some(found) if found >= SIGN_IN_SINCE => Ok(()),
                _ => {
                    let (major, minor, patch) = SIGN_IN_SINCE;
                    Err(format!(
                        "added accounts need Claude Code {major}.{minor}.{patch} or newer, which keeps the \
                         sign-in apart from your own config; this one reports `{}`. Run `claude update`",
                        text.trim()
                    ))
                }
            }
        })
        .clone()
}

fn version(text: &str) -> Option<(u32, u32, u32)> {
    let mut parts = text.split_whitespace().next()?.split('.').map(|part| {
        part.split(|c: char| !c.is_ascii_digit())
            .next()
            .and_then(|digits| digits.parse().ok())
    });
    Some((parts.next()??, parts.next()??, parts.next()??))
}

fn flag_value<'a>(args: &'a [OsString], flag: &str) -> Option<&'a OsStr> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let Some(arg) = arg.to_str() else {
            continue;
        };
        if arg == flag {
            return iter.next().map(OsString::as_os_str);
        }
        if let Some(value) = arg
            .strip_prefix(flag)
            .and_then(|rest| rest.strip_prefix('='))
        {
            return Some(OsStr::new(value));
        }
    }
    None
}

fn is_stream_json(args: &[OsString], flag: &str) -> bool {
    flag_value(args, flag) == Some(OsStr::new("stream-json"))
}

/// Claude Code ignores both formats outside print mode, where its stdout has to stay the terminal.
fn supervise(args: &[OsString]) -> bool {
    let printed = || prints(args, io::stdout().is_terminal());
    is_stream_json(args, "--output-format") && (moves(args) || printed())
        || is_json(args) && !moves(args) && printed()
}

fn is_json(args: &[OsString]) -> bool {
    flag_value(args, "--output-format") == Some(OsStr::new("json"))
}

/// With verbose output this format has every event of the run, else only the result, which reports no usage. `--verbose`
/// turns it on, and so do Claude Code's settings: `verbose` in `.claude.json`, `verbose` or `viewMode` in `settings.json`, and
/// `--settings`.
fn settings_decide(args: &[OsString]) -> bool {
    is_json(args) && !args.iter().any(|arg| arg == "--verbose")
}

/// Claude Code also prints when its stdout is no terminal. `-c` is the only other short flag that takes no value.
fn prints(args: &[OsString], to_terminal: bool) -> bool {
    let flags = ["-p", "--print", "-cp", "-pc"];
    !to_terminal || args.iter().any(|arg| flags.iter().any(|flag| arg == flag))
}

/// Without a stream of input the prompt is in the arguments, and another account would run it again.
fn moves(args: &[OsString]) -> bool {
    is_stream_json(args, "--input-format")
}

fn prompts(args: &[OsString]) -> Option<IsPrompt> {
    is_stream_json(args, "--input-format").then_some(|line| replay(line) == Replay::Turn)
}

/// Where the host's start cut the conversation. A move carries on from its end instead.
const RESUME_POINT_FLAGS: [&str; 2] = ["--resume-session-at", "--resume-drops-turn"];

/// Splits the session-selecting flags out of `args`. `--resume` also takes search text, so only a UUID counts as a session id.
fn strip_session_flags(args: &[OsString]) -> (Vec<OsString>, Option<String>) {
    let mut rest = Vec::with_capacity(args.len());
    let mut session = None;
    let mut remember = |value: &str| {
        if crate::sessions::is_session_id(value) {
            session = Some(value.to_owned());
        }
    };
    let mut iter = args.iter().peekable();
    while let Some(arg) = iter.next() {
        let Some(text) = arg.to_str() else {
            rest.push(arg.clone());
            continue;
        };
        match text {
            "--continue" | "-c" | "--fork-session" => {}
            flag if RESUME_POINT_FLAGS.contains(&flag) => {
                iter.next();
            }
            "--session-id" | "--resume" | "-r" => {
                let value = iter.next_if(|next| !next.to_str().is_some_and(|n| n.starts_with('-')));
                if let Some(value) = value.and_then(|v| v.to_str()) {
                    remember(value);
                }
            }
            _ => match text
                .strip_prefix("--session-id=")
                .or_else(|| text.strip_prefix("--resume="))
            {
                Some(value) => remember(value),
                None if text
                    .split_once('=')
                    .is_some_and(|(flag, _)| RESUME_POINT_FLAGS.contains(&flag)) => {}
                None => rest.push(arg.clone()),
            },
        }
    }
    (rest, session)
}

fn continues(args: &[OsString]) -> bool {
    const FLAGS: [&str; 6] = [
        "--continue",
        "--resume",
        "--fork-session",
        "--from-pr",
        "--teleport",
        "-r",
    ];
    args.iter().filter_map(|arg| arg.to_str()).any(|arg| {
        matches!(arg, "-c" | "-cp" | "-pc")
            || FLAGS.iter().any(|flag| {
                arg == *flag
                    || arg
                        .strip_prefix(flag)
                        .is_some_and(|rest| rest.starts_with('='))
            })
    })
}

fn session_id_arg(args: &[OsString]) -> Option<String> {
    strip_session_flags(args).1
}

fn resume_args(args: &[OsString], session_id: &str) -> Vec<OsString> {
    let mut resumed = strip_session_flags(args).0;
    resumed.push("--resume".into());
    resumed.push(session_id.into());
    resumed
}

/// Claude Code reads these files once, as it starts. `--mcp-config` takes every argument up to the next flag. A value can be
/// a JSON object instead of a path, and a path can start like one.
fn launch_files(args: &[OsString]) -> Vec<LaunchFile> {
    let read = |at, flag, value: &OsStr| {
        let inline: Result<serde_json::Map<String, serde_json::Value>, _> =
            serde_json::from_slice(value.as_encoded_bytes());
        inline
            .is_err()
            .then(|| LaunchFile::read(at, flag, value))
            .flatten()
    };
    let mut files = Vec::new();
    let mut rest = args.iter().enumerate().peekable();
    while let Some((at, arg)) = rest.next() {
        let Some(arg) = arg.to_str() else {
            continue;
        };
        if arg == "--settings" || arg == "--mcp-config" {
            files.extend(rest.next().and_then(|(at, value)| read(at, "", value)));
            while arg == "--mcp-config"
                && let Some((at, value)) =
                    rest.next_if(|(_, next)| !next.as_encoded_bytes().starts_with(b"-"))
            {
                files.extend(read(at, "", value));
            }
            continue;
        }
        for flag in ["--settings=", "--mcp-config="] {
            let value = arg.strip_prefix(flag);
            files.extend(value.and_then(|value| read(at, flag, value.as_ref())));
        }
    }
    files
}

fn continue_line(session_id: &str) -> Vec<u8> {
    let message = serde_json::json!({
        "type": "user",
        "message": { "role": "user", "content": "continue" },
        "parent_tool_use_id": null,
        "session_id": session_id,
    });
    let mut line = message.to_string().into_bytes();
    line.push(b'\n');
    line
}

fn with_id(line: &[u8], id: &str) -> Option<Vec<u8>> {
    let mut line = Line::new(line)?;
    let holder = field(line.root, "response").unwrap_or(line.root);
    line.set_string(field(holder, "request_id"), id, |old| old == id);
    line.finish()
}

fn withdrawn(id: &str) -> Vec<u8> {
    let cancel = serde_json::json!({ "type": "control_cancel_request", "request_id": id });
    format!("{cancel}\n").into_bytes()
}

fn unanswered(id: &str, error: &str) -> Vec<u8> {
    let response = serde_json::json!({
        "type": "control_response",
        "response": { "subtype": "error", "request_id": id, "error": error },
    });
    let mut line = response.to_string().into_bytes();
    line.push(b'\n');
    line
}

#[derive(Deserialize)]
struct ControlRequestLine {
    r#type: String,
    request_id: Option<String>,
    request: Option<ControlRequestBody>,
}

#[derive(Deserialize)]
struct ControlRequestBody {
    subtype: String,
    model: Option<String>,
    #[serde(default)]
    settings: serde_json::Value,
}

fn control_request(line: &[u8]) -> Option<(String, ControlRequestBody)> {
    if !contains(line, b"control_request") {
        return None;
    }
    let parsed: ControlRequestLine = serde_json::from_slice(line).ok()?;
    if parsed.r#type != "control_request" {
        return None;
    }
    parsed.request_id.zip(parsed.request)
}

fn replay(line: &[u8]) -> Replay {
    let Some(message) = Line::new(line).map(|line| entries(line.root)) else {
        return Replay::No;
    };
    let kind = message.get("type").and_then(|kind| string(kind));
    let request = match kind.as_deref() {
        Some("control_request") => control_request(line),
        Some("control_response") => {
            let response = message.get("response");
            return Replay::Answer {
                id: response.and_then(|response| string_field(response, "request_id")),
            };
        }
        Some("user") => return Replay::Turn,
        _ => None,
    };
    let Some((request_id, body)) = request else {
        return Replay::No;
    };
    let merges = match body.subtype.as_str() {
        "initialize"
        | "set_model"
        | "set_permission_mode"
        | "set_max_thinking_tokens"
        | "mcp_set_servers" => false,
        "apply_flag_settings" => true,
        other => {
            return Replay::Once {
                request_id,
                opens: Opens::Nothing,
                cancels: (other == "interrupt").then_some(Cancels::Turn),
                reads: false,
            };
        }
    };
    Replay::Keep {
        slot: body.subtype,
        merges,
        request_id,
        opens: Opens::Nothing,
    }
}

/// Both requests can name a model. Without a name, or with `null` or `default`, Claude Code goes back to its own default
/// model, not to the one it was started with. Settings that say nothing about the model leave it as it is.
fn chosen_model(line: &[u8]) -> Option<Choice> {
    let (_, body) = control_request(line)?;
    let model = match body.subtype.as_str() {
        "set_model" => body.model.as_deref(),
        "apply_flag_settings" => body.settings.get("model")?.as_str(),
        _ => return None,
    };
    Some(Choice {
        session: None,
        model: model.and_then(named_model),
    })
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

#[derive(Deserialize)]
struct StdoutLine {
    r#type: String,
    subtype: Option<String>,
    request_id: Option<String>,
    session_id: Option<String>,
    rate_limit_info: Option<RateLimitInfo>,
    #[serde(default)]
    error: serde_json::Value,
    api_error: Option<String>,
    api_error_params: Option<ApiErrorParams>,
    response: Option<ControlResponseBody>,
}

#[derive(Deserialize)]
struct ApiErrorParams {
    rate_limit_info: Option<RateLimitInfo>,
    #[serde(default)]
    login_expired: bool,
}

impl StdoutLine {
    /// A 401 that can pass has neither of the two marks.
    fn signed_out(&self) -> bool {
        let expired = self
            .api_error_params
            .as_ref()
            .is_some_and(|p| p.login_expired);
        self.error == AUTHENTICATION_FAILED
            && (expired || self.api_error.as_deref() == Some("no_credential"))
    }
}

#[derive(Deserialize)]
struct ControlResponseBody {
    subtype: Option<String>,
    request_id: Option<String>,
    response: Option<Box<RawValue>>,
}

/// The answer to `mcp_set_servers`.
#[derive(Deserialize)]
struct McpServers {
    #[serde(default)]
    added: Vec<String>,
    errors: BTreeMap<String, String>,
}

impl McpServers {
    /// A server that only failed to connect is set all the same, and `added` lists it. Claude Code documents the text
    /// that opens the error of one a policy refused.
    fn left_out(self) -> Vec<String> {
        self.errors
            .into_iter()
            .filter(|(name, error)| {
                !self.added.contains(name) || error.starts_with("Blocked by enterprise")
            })
            .map(|(name, _)| name)
            .collect()
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RateLimitInfo {
    status: Option<String>,
    resets_at: Option<i64>,
    rate_limit_type: Option<String>,
    #[serde(default)]
    is_using_overage: serde_json::Value,
    utilization: Option<f64>,
    #[serde(default)]
    unified_windows: BTreeMap<String, WindowInfo>,
}

#[derive(Deserialize)]
struct WindowInfo {
    utilization: Option<f64>,
    #[serde(rename = "resetsAt")]
    resets_at: Option<i64>,
    status: Option<String>,
}

/// An event does not name the model whose weekly window `seven_day_overage_included` is. `get_usage` does, and Fable is
/// the only one it lists there.
fn stored_name(event_name: &str) -> &str {
    match event_name {
        "seven_day_overage_included" => "seven_day_fable",
        name => name,
    }
}

fn is_rejected(status: &Option<String>) -> bool {
    status.as_deref() == Some("rejected")
}

fn window_of(utilization: Option<f64>, resets_at: Option<i64>, rejected: bool) -> Option<Window> {
    let resets_at = resets_at?;
    let used = utilization.or(rejected.then_some(1.0))?;
    Some(Window::new(used.clamp(0.0, 1.0), resets_at))
}

impl RateLimitInfo {
    fn open_week(&self) -> Option<OpenWeek> {
        if self.is_using_overage != false || self.status.as_deref() != Some("allowed") {
            return None;
        }
        let kind = self.rate_limit_type.as_deref()?;
        if !matches!(kind, "five_hour" | "seven_day") {
            return None;
        }
        let primary = self.unified_windows.get(kind)?;
        if primary.resets_at? != self.resets_at?
            || self
                .utilization
                .is_some_and(|used| Some(used) != primary.utilization)
            || self.unified_windows.iter().any(|(name, w)| {
                rank::family(name).is_none()
                    && (w.status.as_deref() != Some("allowed")
                        || w.resets_at.is_none()
                        || !w.utilization.is_some_and(|used| (0.0..1.0).contains(&used)))
            })
        {
            return None;
        }
        let week = self.unified_windows.get("seven_day")?;
        OpenWeek::new(week.utilization?, week.resets_at?)
    }

    fn windows(&self) -> BTreeMap<String, Window> {
        let mut windows: BTreeMap<String, Window> = self
            .unified_windows
            .iter()
            .filter_map(|(name, info)| {
                let window =
                    window_of(info.utilization, info.resets_at, is_rejected(&info.status))?;
                Some((stored_name(name).to_owned(), window))
            })
            .collect();
        if windows.is_empty()
            && let Some(name) = &self.rate_limit_type
            && let Some(window) =
                window_of(self.utilization, self.resets_at, is_rejected(&self.status))
        {
            windows.insert(stored_name(name).to_owned(), window);
        }
        windows
    }

    fn blocked_until(&self) -> Option<i64> {
        self.resets_at.or_else(|| {
            self.unified_windows
                .values()
                .filter(|info| is_rejected(&info.status))
                .filter_map(|info| info.resets_at)
                .max()
        })
    }

    /// The model's own window, when nothing else of the account ran out.
    fn model_window(&self) -> Option<(String, Window)> {
        let name = self.rate_limit_type.as_ref()?;
        let account_too = self
            .unified_windows
            .iter()
            .any(|(name, info)| is_rejected(&info.status) && rank::family(name).is_none());
        if rank::family(name).is_none() || account_too {
            return None;
        }
        let resets_at = self.blocked_until()?;
        Some((name.clone(), Window::new(1.0, resets_at)))
    }
}

const AUTHENTICATION_FAILED: &str = "authentication_failed";

const PARSE_MARKERS: [&[u8]; 5] = [
    AUTHENTICATION_FAILED.as_bytes(),
    b"rate_limit",
    b"usage_limit_reached",
    br#""subtype":"init""#,
    b"control_",
];

/// The codes Claude Code gives a 403 that it words as a plan that has ended or a payment that is past due. Any other 403,
/// such as one for a conversation from another organization, has other codes.
const UNPAID: &str = "oauth_org_not_allowed";
const UNPAID_RESULT: &str = "oauth_not_allowed_for_organization";

fn unpaid(event: &serde_json::Value) -> bool {
    event["api_error_status"] == 403
        && match event["type"].as_str() {
            Some("assistant") => event["error"] == UNPAID,
            Some("result") => event["is_error"] == true && event["api_error_code"] == UNPAID_RESULT,
            _ => false,
        }
}

fn session_of(id: Option<&str>) -> Option<String> {
    id.filter(|id| crate::sessions::is_session_id(id))
        .map(str::to_owned)
}

fn classify(line: &[u8]) -> Signal {
    if [UNPAID, UNPAID_RESULT]
        .iter()
        .any(|code| contains(line, code.as_bytes()))
        && let Ok(event) = serde_json::from_slice(line)
        && unpaid(&event)
    {
        return Signal::BillingSuspended {
            turn_end: event["type"] == "result",
            session: session_of(event["session_id"].as_str()),
        };
    }
    // A JSON string never holds an unescaped quote, so only a real result line starts like this.
    if line.starts_with(br#"{"type":"result""#) {
        return Signal::TurnEnd;
    }
    if !PARSE_MARKERS.iter().any(|marker| contains(line, marker)) {
        return Signal::Pass;
    }
    let Ok(parsed) = serde_json::from_slice::<StdoutLine>(line) else {
        return Signal::Pass;
    };
    match parsed.r#type.as_str() {
        "rate_limit_event" => parsed
            .rate_limit_info
            .map_or(Signal::Pass, |info| classify_rate_limit(&info)),
        "assistant" if parsed.api_error.as_deref() == Some("usage_limit_reached") => {
            let info = parsed
                .api_error_params
                .and_then(|params| params.rate_limit_info);
            let session = session_of(parsed.session_id.as_deref());
            match info.as_ref().and_then(RateLimitInfo::model_window) {
                Some((name, window)) => Signal::ModelLimitReached {
                    name,
                    window,
                    session,
                },
                None => Signal::LimitReached {
                    resets_at: info.and_then(|info| info.blocked_until()),
                    session,
                    request_id: None,
                },
            }
        }
        "assistant" if parsed.signed_out() => Signal::SignedOut {
            session: session_of(parsed.session_id.as_deref()),
        },
        "system" if parsed.subtype.as_deref() == Some("init") => {
            parsed.session_id.map_or(Signal::Pass, Signal::SessionId)
        }
        "control_response" => parsed
            .response
            .and_then(|response| {
                let servers = response
                    .response
                    .and_then(|body| serde_json::from_str::<McpServers>(body.get()).ok());
                Some(Signal::Response {
                    id: response.request_id?,
                    session: None,
                    refused: response.subtype.as_deref() == Some("error"),
                    unauthenticated: false,
                    ends_turn: false,
                    cancelled: false,
                    left_out: servers.map(McpServers::left_out).unwrap_or_default(),
                })
            })
            .unwrap_or(Signal::Pass),
        "control_request" => parsed
            .request_id
            .map_or(Signal::Pass, |id| Signal::Asks { id, about: None }),
        "control_cancel_request" => parsed
            .request_id
            .map_or(Signal::Pass, |id| Signal::Withdraws { id, over: true }),
        _ => Signal::Pass,
    }
}

/// Claude Code shows its own errors and what a local command such as `/cost` prints as assistant lines too, with no real
/// model. A result ends such a turn without an error as well, so it counts only with output of the model. The order of the
/// fields differs between versions.
fn served(line: &[u8]) -> bool {
    if !contains(line, br#""assistant""#) && !contains(line, br#""result""#) {
        return false;
    }
    let Ok(event) = serde_json::from_slice::<serde_json::Value>(line) else {
        return false;
    };
    match event["type"].as_str() {
        Some("assistant") => {
            event["error"].is_null()
                && event["is_api_error_message"] != true
                && event["message"]["model"] != "<synthetic>"
        }
        Some("result") => {
            let output = event["usage"]["output_tokens"].as_u64();
            event["is_error"] == false && output.is_some_and(|tokens| tokens > 0)
        }
        _ => false,
    }
}

fn classify_rate_limit(info: &RateLimitInfo) -> Signal {
    let mut windows = info.windows();
    if is_rejected(&info.status) {
        let model_window = info.model_window();
        let blocked_until = match model_window {
            Some(_) => None,
            None => info.blocked_until(),
        };
        windows.extend(model_window);
        return Signal::Rejected(UsageUpdate {
            windows,
            blocked_until,
        });
    }
    if windows.is_empty() {
        return Signal::Pass;
    }
    let update = UsageUpdate {
        windows,
        blocked_until: None,
    };
    if update.windows.contains_key("seven_day") {
        Signal::ClaudeWeek(info.open_week(), update)
    } else {
        Signal::Usage(update)
    }
}

fn rewrite(bytes: &[u8], view: &LazyView) -> Option<Vec<u8>> {
    let limit_result = bytes.starts_with(br#"{"type":"result""#) && contains(bytes, b"hit your");
    if !limit_result
        && !matches!(
            classify(bytes),
            Signal::Usage(_)
                | Signal::ClaudeWeek(..)
                | Signal::Rejected(_)
                | Signal::LimitReached { .. }
                | Signal::ModelLimitReached { .. }
                | Signal::Response { .. }
        )
    {
        return None;
    }
    let mut line = Line::new(bytes)?;
    let root = line.root;
    if string_field(root, "type").as_deref() == Some("control_response") {
        let body = field(root, "response").and_then(|r| field(r, "response"))?;
        plan_usage::pool(&mut line, body, view);
        return line.finish();
    }
    let view = view();
    match string_field(root, "type").as_deref() {
        Some("rate_limit_event") => pool_info(&mut line, field(root, "rate_limit_info")?, &view),
        Some("assistant")
            if string_field(root, "api_error").as_deref() == Some("usage_limit_reached") =>
        {
            let info = field(root, "api_error_params").and_then(|p| field(p, "rate_limit_info"))?;
            let shown = number_field(info, "resetsAt");
            pool_info(&mut line, info, &view);
            let content = field(root, "message").and_then(|m| field(m, "content"))?;
            for text in items(content)
                .into_iter()
                .filter_map(|part| field(part, "text"))
            {
                retime(&mut line, text, shown, &view);
            }
        }
        Some("result") if field(root, "is_error").map(RawValue::get) == Some("true") => {
            let free_at = || rank::free_at(&view.own, view.model.as_deref(), view.now);
            let shown = view.own.blocked_until.or_else(free_at);
            retime(&mut line, field(root, "result")?, shown, &view);
        }
        _ => {}
    }
    line.finish()
}

fn pool_info(line: &mut Line, info: &RawValue, view: &View) {
    let mut set = |part: &RawValue, name: &str| {
        if is_rejected(&string_field(part, "status")) {
            if let Some(until) = view.pool.all_out_until {
                line.set_integer(field(part, "resetsAt"), until);
            }
        } else if let Some(pooled) = view.pool.windows.get(stored_name(name)) {
            line.set_fraction(field(part, "utilization"), pooled.used);
            line.set_integer(field(part, "resetsAt"), pooled.resets_at);
        }
    };
    if let Some(name) = string_field(info, "rateLimitType") {
        set(info, &name);
    }
    for (name, part) in field(info, "unifiedWindows")
        .map(entries)
        .unwrap_or_default()
    {
        set(part, &name);
    }
}

fn retime(line: &mut Line, text: &RawValue, shown: Option<i64>, view: &View) {
    let (Some(until), Some(shown), Some(message)) = (view.pool.all_out_until, shown, string(text))
    else {
        return;
    };
    if let Some((old, new)) = reset_text(&message, shown, until, view.now) {
        line.replace_within(text, &old, &new);
    }
}

/// Claude Code's reset time in `message` ("resets Dec 11, 6am (UTC)", with the year when it is not this year's),
/// which reads `shown`, and the same text for `until` in the same time zone.
fn reset_text(message: &str, shown: i64, until: i64, now: i64) -> Option<(String, String)> {
    let rest = &message[message.find("resets ")? + "resets ".len()..];
    let old = &rest[..rest.find(" (")?];
    let parts: Vec<&str> = old.split(", ").collect();
    let (date, year, time) = match parts[..] {
        [date, time] => (date, None, time),
        [date, year, time] => (date, Some(year.parse::<i64>().ok()?), time),
        _ => return None,
    };
    let (month, day) = date.split_once(' ')?;
    let month = MONTHS.iter().position(|name| *name == month)? as i64 + 1;
    let day: i64 = day.parse().ok()?;
    let (hm, pm) = match time.strip_suffix("pm") {
        Some(hm) => (hm, true),
        None => (time.strip_suffix("am")?, false),
    };
    let (hour, minute) = match hm.split_once(':') {
        Some((hour, minute)) => (hour.parse::<i64>().ok()?, minute.parse::<i64>().ok()?),
        None => (hm.parse().ok()?, 0),
    };
    let new = clock::render_in_zone_showing(
        shown,
        now,
        until,
        |local, today| {
            local.date() == (year.unwrap_or(today.year), month, day)
                && local.hour12() == (hour, pm)
                && local.minute == minute
        },
        |local, today| {
            let (hour, pm) = local.hour12();
            let year = match local.year == today.year {
                true => String::new(),
                false => format!(", {}", local.year),
            };
            let minute = match local.minute {
                0 => String::new(),
                minute => format!(":{minute:02}"),
            };
            let half = if pm { "pm" } else { "am" };
            format!(
                "{} {}{year}, {hour}{minute}{half}",
                local.month_name(),
                local.day
            )
        },
    )?;
    Some((old.to_owned(), new))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Account, DEFAULT_ACCOUNT};
    use crate::usage::AccountId;

    const WARNING: &str = include_str!("../tests/fixtures/rate_limit_warning.json");
    const BOTH_WINDOWS: &str = include_str!("../tests/fixtures/rate_limit_both_windows.json");
    const REJECTED: &str = include_str!("../tests/fixtures/rate_limit_rejected.json");
    const ASSISTANT_LIMIT: &str = include_str!("../tests/fixtures/assistant_limit.json");
    const RESULT_LIMIT: &str = include_str!("../tests/fixtures/result_limit.json");
    const INITIALIZE_REQUEST: &str = include_str!("../tests/fixtures/initialize_request.json");
    const INITIALIZE_RESPONSE: &str = include_str!("../tests/fixtures/initialize_response.json");
    const SYSTEM_INIT: &str = include_str!("../tests/fixtures/system_init.json");
    const LOCAL_COMMAND: &str = include_str!("../tests/fixtures/claude_local_command.jsonl");
    const ASSISTANT_TEXT: &str = include_str!("../tests/fixtures/assistant_text.json");

    const SESSION: &str = "0b8f6a52-3d7e-4a19-8c24-6f1e9d7b5a30";

    fn args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    fn strings(items: &[OsString]) -> Vec<&str> {
        items.iter().filter_map(|item| item.to_str()).collect()
    }

    #[test]
    fn the_callers_default_home_runs_untouched() {
        let home = ADAPTER.default_home().expect("a home directory");
        let account = Account::new(AccountId::new(DEFAULT_ACCOUNT), home);
        let caller = args(&["-p", "hi"]);
        let command = ADAPTER
            .command(Path::new("hs-no-such-cli"), &account, &caller)
            .expect("default home");
        assert_eq!(command.get_args().collect::<Vec<_>>(), caller);
        assert!(command.get_envs().all(|(_, value)| value.is_none()));
    }

    #[test]
    fn a_route_name_in_any_case_is_blanked() {
        let caller = r#"{"env":{"anthropic_base_url":"http://127.0.0.1:9","Anthropic_Api_Key":"k","KEEP":"1"}}"#;
        let routed = without_routes(&args(&["--settings", caller]), false).expect("inline object");
        let settings: serde_json::Value = serde_json::from_str(strings(&routed)[3]).expect("json");
        let env = settings["env"].as_object().expect("env");
        for (name, value) in env {
            let route = ADAPTER
                .route_env
                .iter()
                .any(|r| r.eq_ignore_ascii_case(name));
            assert!(!route || value == "", "{name} keeps {value}");
        }
        assert_eq!(env["KEEP"], "1");
    }

    fn window(used: f64, resets_at: i64) -> Window {
        Window::new(used, resets_at)
    }

    #[test]
    fn seven_day_warning_is_a_usage_update() {
        let expected = UsageUpdate {
            windows: [("seven_day".to_owned(), window(0.79, 1_797_069_600))].into(),
            blocked_until: None,
        };
        assert_eq!(
            classify(WARNING.as_bytes()),
            Signal::ClaudeWeek(None, expected)
        );
    }

    #[test]
    fn both_windows_are_reported_separately() {
        let expected = UsageUpdate {
            windows: [
                ("five_hour".to_owned(), window(0.0, 1_796_706_000)),
                ("seven_day".to_owned(), window(0.0, 1_797_220_800)),
            ]
            .into(),
            blocked_until: None,
        };
        assert_eq!(
            classify(BOTH_WINDOWS.as_bytes()),
            Signal::ClaudeWeek(None, expected)
        );
    }

    #[test]
    fn rejected_event_blocks_until_the_reset_time() {
        let expected = UsageUpdate {
            windows: [("seven_day".to_owned(), window(1.0, 1_796_968_800))].into(),
            blocked_until: Some(1_796_968_800),
        };
        assert_eq!(classify(REJECTED.as_bytes()), Signal::Rejected(expected));
    }

    #[test]
    fn limit_error_carries_the_reset_time_and_only_a_valid_session_id() {
        let limit = |session: Option<&str>| Signal::LimitReached {
            resets_at: Some(1_796_968_800),
            session: session.map(str::to_owned),
            request_id: None,
        };
        assert_eq!(classify(ASSISTANT_LIMIT.as_bytes()), limit(Some(SESSION)));
        let invalid = ASSISTANT_LIMIT.replace(SESSION, "../not-a-session");
        assert_eq!(classify(invalid.as_bytes()), limit(None));
    }

    #[test]
    fn a_model_limit_that_comes_with_an_account_limit_blocks_the_account() {
        let model_only = ASSISTANT_LIMIT.replace("seven_day", "seven_day_opus");
        assert!(matches!(
            classify(model_only.as_bytes()),
            Signal::ModelLimitReached { name, .. } if name == "seven_day_opus"
        ));
        let both = model_only.replace(
            r#""unifiedWindows":{"#,
            r#""unifiedWindows":{"five_hour":{"utilization":1,"resetsAt":1796968800,"status":"rejected"},"#,
        );
        assert!(matches!(
            classify(both.as_bytes()),
            Signal::LimitReached {
                resets_at: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn a_result_line_ends_the_turn() {
        assert_eq!(classify(RESULT_LIMIT.as_bytes()), Signal::TurnEnd);
    }

    #[test]
    fn only_an_answer_of_the_model_shows_that_the_account_serves_the_session() {
        let done = r#"{"type":"result","subtype":"success","is_error":false,"result":"hi","usage":{"output_tokens":4}}"#;
        let type_last =
            r#"{"is_error":false,"usage":{"output_tokens":4},"subtype":"success","type":"result"}"#;
        for line in [ASSISTANT_TEXT, done, type_last] {
            assert!(served(line.as_bytes()), "{line}");
        }
        // What `/cost` prints, with the fields of its result in the order of either version.
        for line in LOCAL_COMMAND.lines() {
            let kind = &serde_json::from_str::<serde_json::Value>(line).expect("json")["type"];
            let rest = line.replacen(&format!(r#""type":{kind},"#), "", 1);
            let type_first = rest.replacen('{', &format!(r#"{{"type":{kind},"#), 1);
            for line in [line, &type_first] {
                assert!(!served(line.as_bytes()), "{line}");
            }
        }
        let signed_out = r#"{"type":"assistant","message":{"role":"assistant","model":"<synthetic>","content":[{"type":"text","text":"Not logged in"}]},"error":"authentication_failed"}"#;
        let limits = [WARNING, REJECTED, ASSISTANT_LIMIT, RESULT_LIMIT];
        let others = [SYSTEM_INIT, INITIALIZE_RESPONSE, signed_out, ""];
        for line in limits.into_iter().chain(others) {
            assert!(!served(line.as_bytes()), "{line}");
        }
    }

    #[test]
    fn only_a_print_run_is_one_shot() {
        assert!((ADAPTER.one_shot)(&args(&["--resume", SESSION, "-p"])));
        assert!((ADAPTER.one_shot)(&args(&["--print", "hi"])));
        assert!((ADAPTER.one_shot)(&args(&["-cp", "hi"])));
        assert!(!(ADAPTER.one_shot)(&args(&["--resume", SESSION, "hi"])));
    }

    #[test]
    fn init_line_yields_the_session_id() {
        assert_eq!(
            classify(SYSTEM_INIT.as_bytes()),
            Signal::SessionId(SESSION.to_owned())
        );
    }

    #[test]
    fn control_response_yields_its_request_id_and_what_was_refused() {
        let response = |id: &str, refused| Signal::Response {
            id: id.to_owned(),
            session: None,
            refused,
            unauthenticated: false,
            ends_turn: false,
            cancelled: false,
            left_out: Vec::new(),
        };
        assert_eq!(
            classify(INITIALIZE_RESPONSE.as_bytes()),
            response("zm3zhbwdpx", false)
        );
        let error = br#"{"type":"control_response","response":{"subtype":"error","request_id":"r2","error":"no"}}"#;
        assert_eq!(classify(error), response("r2", true));
        let servers = br#"{"type":"control_response","response":{"subtype":"success","request_id":"r3","response":{"added":["down","managed"],"removed":[],"errors":{"down":"connection refused","managed":"Blocked by enterprise managed policy","policy":"Blocked by enterprise policy"}}}}"#;
        let Signal::Response { left_out, .. } = classify(servers) else {
            panic!("not a response");
        };
        assert_eq!(left_out, ["managed", "policy"]);
    }

    #[test]
    fn a_question_and_its_cancellation_have_an_id_and_so_does_the_answer() {
        let id = || "q".to_owned();
        let asks = br#"{"type":"control_request","request_id":"q","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"\ud800","request_id":"x"}}}"#;
        let about = None;
        assert_eq!(classify(asks), Signal::Asks { id: id(), about });
        let cancels = withdrawn("q");
        let over = true;
        assert_eq!(classify(&cancels), Signal::Withdraws { id: id(), over });
        let allows = br#"{"type":"control_response","response":{"subtype":"success","request_id":"q","response":{"behavior":"allow","updatedInput":{"command":"\ud800"}}}}"#;
        assert_eq!(replay(allows), Replay::Answer { id: Some(id()) });
        for (line, renamed) in [
            (&asks[..], r#""request_id":"r","request":"#),
            (&cancels, r#""request_id":"r""#),
            (allows, r#""request_id":"r","response":"#),
        ] {
            let renamed_line = with_id(line, "r").expect("an id");
            let renamed_line = String::from_utf8(renamed_line).expect("utf-8");
            assert!(renamed_line.contains(renamed), "{renamed_line}");
        }
    }

    #[test]
    fn a_reset_goes_to_the_default_model_and_other_settings_keep_the_model() {
        for (request, expected) in [
            (r#"{"subtype":"set_model","model":"opus"}"#, Some("opus")),
            (r#"{"subtype":"set_model","model":null}"#, None),
            (r#"{"subtype":"set_model","model":"default"}"#, None),
            (r#"{"subtype":"set_model"}"#, None),
            (
                r#"{"subtype":"apply_flag_settings","settings":{"model":"opus"}}"#,
                Some("opus"),
            ),
            (
                r#"{"subtype":"apply_flag_settings","settings":{"model":null}}"#,
                None,
            ),
            (
                r#"{"subtype":"apply_flag_settings","settings":{"effortLevel":"high"}}"#,
                Some("before"),
            ),
            (
                r#"{"subtype":"initialize","settings":"any"}"#,
                Some("before"),
            ),
        ] {
            let line =
                format!(r#"{{"type":"control_request","request_id":"r","request":{request}}}"#);
            let model = match chosen_model(line.as_bytes()) {
                Some(choice) => choice.model,
                None => Some("before".to_owned()),
            };
            assert_eq!(model.as_deref(), expected, "{request}");
        }
    }

    #[test]
    fn prose_that_mentions_the_limit_words_is_not_a_limit() {
        assert_eq!(classify(ASSISTANT_TEXT.as_bytes()), Signal::Pass);
    }

    #[test]
    fn unrelated_and_malformed_lines_pass() {
        assert_eq!(
            classify(br#"{"type":"user","content":"{\"type\":\"result\"}"}"#),
            Signal::Pass
        );
        assert_eq!(classify(b"rate_limit but not json"), Signal::Pass);
        assert_eq!(classify(b""), Signal::Pass);
    }

    #[test]
    fn rejected_event_without_unified_windows_still_blocks() {
        let line = br#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":50,"rateLimitType":"five_hour"}}"#;
        let expected = UsageUpdate {
            windows: [("five_hour".to_owned(), window(1.0, 50))].into(),
            blocked_until: Some(50),
        };
        assert_eq!(classify(line), Signal::Rejected(expected));
    }

    #[test]
    fn a_new_id_replaces_only_the_id_of_the_request() {
        for line in [
            r#"{"type":"control_request","request_id":"a","request":{"subtype":"set_model","model":"a"}}"#,
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"a"}}"#,
        ] {
            let changed = with_id(line.as_bytes(), "b\"").expect("an id");
            let expected = line.replace(r#""request_id":"a""#, r#""request_id":"b\"""#);
            assert_eq!(String::from_utf8(changed).expect("utf-8"), expected);
        }
    }

    #[test]
    fn replay_keeps_the_setup_requests_and_ignores_the_rest() {
        assert_eq!(
            replay(INITIALIZE_REQUEST.as_bytes()),
            Replay::Keep {
                slot: "initialize".to_owned(),
                merges: false,
                request_id: "zm3zhbwdpx".to_owned(),
                opens: Opens::Nothing,
            }
        );
        let set_model = br#"{"type":"control_request","request_id":"r2","request":{"subtype":"set_model","model":"x"}}"#;
        assert_eq!(
            replay(set_model),
            Replay::Keep {
                slot: "set_model".to_owned(),
                merges: false,
                request_id: "r2".to_owned(),
                opens: Opens::Nothing,
            }
        );
        let settings = br#"{"type":"control_request","request_id":"r4","request":{"subtype":"apply_flag_settings","settings":{}}}"#;
        assert!(matches!(
            replay(settings),
            Replay::Keep { merges: true, .. }
        ));
        let servers = br#"{"type":"control_request","request_id":"r6","request":{"subtype":"mcp_set_servers","servers":{}}}"#;
        assert_ne!(replay(servers), Replay::No);
        let interrupt =
            br#"{"type":"control_request","request_id":"r3","request":{"subtype":"interrupt"}}"#;
        assert_eq!(
            replay(interrupt),
            Replay::Once {
                request_id: "r3".to_owned(),
                opens: Opens::Nothing,
                cancels: Some(Cancels::Turn),
                reads: false,
            }
        );
        let user = br#"{"type":"user","message":{"role":"user","content":"control_request, control_response"}}"#;
        assert_eq!(replay(user), Replay::Turn);
        assert_eq!(
            replay(INITIALIZE_RESPONSE.as_bytes()),
            Replay::Answer {
                id: Some("zm3zhbwdpx".to_owned())
            }
        );
    }

    #[test]
    fn supervises_output_with_usage_and_moves_only_with_stream_json_input() {
        let both = args(&[
            "--output-format",
            "stream-json",
            "--verbose",
            "--input-format=stream-json",
        ]);
        assert!(supervise(&both) && moves(&both));
        for print in ["-p", "--print", "-cp"] {
            let output_only = args(&[print, "hello", "--output-format=stream-json"]);
            assert!(supervise(&output_only) && !moves(&output_only));
            assert!(prints(&output_only, true));
        }
        let no_flag = args(&["hello", "--output-format=stream-json"]);
        assert!(prints(&no_flag, false) && !prints(&no_flag, true));
        let mut json = args(&["-p", "hello", "--output-format", "json"]);
        assert!(supervise(&json) && settings_decide(&json));
        assert!(prints(&json, true));
        json.push("--verbose".into());
        assert!(supervise(&json) && !settings_decide(&json));
        // Claude Code refuses this pair, so nothing can move.
        json.push("--input-format=stream-json".into());
        assert!(!supervise(&json));
        assert!(!supervise(&args(&["-p", "hello"])));
        assert!(!supervise(&args(&[])));
    }

    #[test]
    fn resume_args_drops_session_flags_in_every_form_and_appends_resume() {
        let original = args(&[
            "--output-format",
            "stream-json",
            &format!("--session-id={SESSION}"),
            "--model",
            "opus",
            "--continue",
            "-c",
            "--fork-session",
            "--session-id",
            SESSION,
            "--resume",
            SESSION,
            &format!("--resume={SESSION}"),
            "--resume-session-at",
            SESSION,
            &format!("--resume-drops-turn={SESSION}"),
        ]);
        let resumed = resume_args(&original, "new-session");
        assert_eq!(
            strings(&resumed),
            [
                "--output-format",
                "stream-json",
                "--model",
                "opus",
                "--resume",
                "new-session"
            ]
        );
    }

    #[test]
    fn resume_flag_without_a_value_does_not_eat_the_next_flag() {
        let resumed = resume_args(&args(&["--resume", "--verbose"]), "s");
        assert_eq!(strings(&resumed), ["--verbose", "--resume", "s"]);
    }

    #[test]
    fn session_id_comes_from_either_flag_form() {
        assert_eq!(
            session_id_arg(&args(&[&format!("--session-id={SESSION}")])).as_deref(),
            Some(SESSION)
        );
        assert_eq!(
            session_id_arg(&args(&["--resume", SESSION])).as_deref(),
            Some(SESSION)
        );
        assert_eq!(session_id_arg(&args(&["--resume", "fix the build"])), None);
        assert_eq!(session_id_arg(&args(&["-p", "hi"])), None);
    }

    #[test]
    fn continue_line_is_a_user_message_for_the_session() {
        let line = continue_line(SESSION);
        assert_eq!(line.last(), Some(&b'\n'));
        let parsed: serde_json::Value = serde_json::from_slice(&line).expect("json");
        assert_eq!(parsed["type"], "user");
        assert_eq!(parsed["message"]["role"], "user");
        assert_eq!(parsed["message"]["content"], "continue");
        assert_eq!(parsed["session_id"], SESSION);
    }

    const NOW: i64 = 1_796_860_000;
    const SHOWN: i64 = 1_796_968_800;
    const SOONER: i64 = SHOWN - 41_400;

    fn view_of(windows: &[(&str, Window)], all_out_until: Option<i64>) -> View {
        View {
            pool: crate::usage::Pool {
                windows: windows.iter().map(|(n, w)| ((*n).to_owned(), *w)).collect(),
                all_out_until,
            },
            own: crate::usage::Usage {
                blocked_until: Some(SHOWN),
                ..Default::default()
            },
            alone: false,
            model: None,
            now: NOW,
        }
    }

    fn shown(line: &str, view: &LazyView) -> String {
        rewrite(line.as_bytes(), view).map_or_else(
            || line.to_owned(),
            |bytes| String::from_utf8(bytes).expect("utf-8"),
        )
    }

    #[test]
    fn a_rate_limit_event_shows_the_pool_in_the_clis_own_shape() {
        let pool = || view_of(&[("seven_day", window(0.5, 1_797_000_000))], None);
        assert_eq!(
            shown(WARNING, &pool),
            WARNING
                .replace("0.79", "0.5")
                .replace("1797069600", "1797000000")
        );
        assert_eq!(shown(REJECTED, &pool), REJECTED);
    }

    #[test]
    fn when_every_account_is_out_the_limit_lines_show_the_soonest_reset() {
        let out = || view_of(&[("seven_day", window(0.9, 1_797_000_000))], Some(SOONER));
        assert_eq!(
            shown(REJECTED, &out),
            REJECTED.replace("1796968800", "1796927400")
        );
        assert_eq!(
            shown(ASSISTANT_LIMIT, &out),
            ASSISTANT_LIMIT
                .replace("1796968800", "1796927400")
                .replace("resets Dec 11, 6am", "resets Dec 10, 6:30pm")
        );
        assert_eq!(
            shown(RESULT_LIMIT, &out),
            RESULT_LIMIT.replace("resets Dec 11, 6am", "resets Dec 10, 6:30pm")
        );
        let two_models_out = || {
            let mut view = out();
            view.own.blocked_until = None;
            let resets = [
                ("seven_day_opus", SHOWN + 4 * 86_400),
                ("seven_day_sonnet", SHOWN),
            ];
            view.own.windows = resets
                .map(|(name, at)| (name.to_owned(), window(1.0, at)))
                .into();
            view.model = Some("claude-sonnet-5-6".to_owned());
            view
        };
        assert_eq!(
            shown(RESULT_LIMIT, &two_models_out),
            shown(RESULT_LIMIT, &out)
        );
        assert_eq!(shown(ASSISTANT_TEXT, &out), ASSISTANT_TEXT);
        assert_eq!(shown(SYSTEM_INIT, &out), SYSTEM_INIT);
    }

    #[test]
    fn while_an_account_has_room_the_limit_reply_is_the_clis_own() {
        let free = || view_of(&[], None);
        assert_eq!(shown(ASSISTANT_LIMIT, &free), ASSISTANT_LIMIT);
        assert_eq!(shown(RESULT_LIMIT, &free), RESULT_LIMIT);
    }

    #[test]
    fn a_reset_time_is_moved_in_the_clis_own_time_zone() {
        let message = "You've hit your session limit · resets Dec 11, 1am (America/New_York)";
        let next_year = SHOWN + 21 * 86_400 + 1_800;
        assert_eq!(
            reset_text(message, SHOWN, next_year, NOW),
            Some(("Dec 11, 1am".to_owned(), "Jan 1, 2027, 1:30am".to_owned()))
        );
        assert_eq!(reset_text("resets soon (UTC)", SHOWN, next_year, NOW), None);
    }

    #[test]
    fn only_a_missing_or_refused_sign_in_signs_the_account_out() {
        let signals = |stream: &str| {
            stream
                .lines()
                .map(|l| classify(l.as_bytes()))
                .collect::<Vec<_>>()
        };
        let signed_out = |signal: &Signal| matches!(signal, Signal::SignedOut { session: Some(_) });
        for stream in [
            include_str!("../tests/fixtures/claude_no_credential.jsonl"),
            include_str!("../tests/fixtures/claude_login_expired.jsonl"),
        ] {
            assert_eq!(signals(stream).iter().filter(|s| signed_out(s)).count(), 1);
        }
        let can_pass = include_str!("../tests/fixtures/claude_unauthorized.jsonl");
        assert!(!signals(can_pass).iter().any(signed_out));
        let said = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"authentication_failed, no_credential"}]}}"#;
        assert_eq!(classify(said.as_bytes()), Signal::Pass);
    }

    #[test]
    fn auth_status_tells_whether_the_sign_in_works() {
        let says = |stdout: &str| {
            sign_in(&Output {
                stdout: stdout.into(),
                ..Output::default()
            })
        };
        let out = "{\n  \"loggedIn\": false,\n  \"authMethod\": \"none\"\n}\n";
        assert_eq!(says(out), Some(SignIn::Gone));
        assert_eq!(says(&out.replace("false", "true")), Some(SignIn::Works));
        assert_eq!(says(""), None);
    }
}
