//! Stand-in for a vendor CLI, driven by the e2e tests. It never reads anything inside its home directory, except its config
//! files as Codex.
//!
//! It names itself after the last component of its sign-in folder (`CODEX_HOME`; for Claude Code
//! `CLAUDE_SECURESTORAGE_CONFIG_DIR`, else `CLAUDE_CONFIG_DIR`, else `~/.claude`) and keeps notes in `$FAKE_DIR`:
//! `<name>.args` (its arguments, one per line), `<name>.config` (the `CLAUDE_CONFIG_DIR` it saw, or `unset`),
//! `<name>.stdin` (every stdin line) and `login.txt`. Plain output says `route=inherited` when a route or key reaches it
//! from its environment or, as Claude Code applies it, from `settings.json` in its config folder. Like Claude Code, a
//! stream-json turn appends its user line to
//! `projects/<session>.jsonl` in `CLAUDE_CONFIG_DIR`, else `~/.claude`. Without `--input-format stream-json` it runs one
//! turn and reads no stdin, and exits 1 after a script that ends in an error result. With `--output-format json`
//! it prints the script of that turn as one JSON array when `--verbose` or `"verbose": true` in `.claude.json` asks for
//! verbose output, else only its last line. As Claude Code, `--version` prints `$FAKE_CLAUDE_VERSION`.
//! `$FAKE_DIR/<name>.behavior` picks what a stream-json turn does: `ok` (default), `limited`, `early` (limited before
//! the line that names the session), `partway` (limited once it has the start of the next line, of which it reads no
//! more; a process it leaves behind holds its stdin, reads the rest once `$FAKE_DIR/drain` exists and notes it in
//! `<name>.left`), `stuck` (the same, but at `initialize`), `working` (says so and works on for ten seconds, with a lock on
//! `$FAKE_DIR/<name>.working` while it lives), `held` (ends with the lines of `$FAKE_DIR/end` once that exists), `outlived`
//! (the same, but a process it leaves behind holds its stdout until `$FAKE_DIR/drain` exists), `exit3` or `die`. While `limited` it leaves a control request whose id starts with `open` without an answer;
//! `missing` makes a `--resume` start exit 1 at once, as Claude Code does when it finds no saved conversation;
//! `refusing` refuses every permission mode, every MCP server and the request `open`; `repeating` gives each of its answers
//! twice until its first turn; `asking` asks the host something before it answers
//! `initialize` and takes the next line as the answer; `interrupted` leaves a turn open until the next line, an
//! `interrupt`, hits its limit then and answers the request after that, `confirming` before that; `stopping` says `ready` in a turn and hits its
//! limit once SIGTERM comes. Every behavior refuses a control request or ACP method named
//! `unknown`. As Antigravity, `disabled` ends a print-mode turn with the 403 of an
//! account its provider disabled and `refusing` refuses to load or resume any session.
//! `$FAKE_DIR/<name>.usage`, when present, is the line that answers Claude Code's `get_usage` and what `agy usage --json`
//! prints. The file `usage-cache` in
//! the config folder comes before it: as Claude Code does, the stand-in answers with the usage cached there, whichever
//! account cached it.
//! What a CLI prints when it cannot sign in was captured from Claude Code 2.1.356, codex 0.179.0 and agy 1.6.3 with
//! empty or placeholder sign-ins: `signed-out` has none, `revoked` has one its provider took back, `unauthorized` gets a
//! 401 that can pass, and `offline` has no network. As Codex, `keyless` is signed in, but its session is on another
//! provider that wants a key. `auth status`, Codex's `account/read` and `agy usage` say so too.
//! A stream-json start writes the settings and MCP servers it has to `<name>.loaded`, and its answers name the servers. Like
//! Claude Code, it exits 1 when it cannot read a file that names them.
//! `$FAKE_DIR/<name>.script`, when present, holds the stdout lines of a turn instead (Claude, `codex app-server` and
//! `agy acp`).
//! A start that runs a session obeys these before it says a thing: `failing` complains on stderr and exits 3, as a CLI that
//! is signed out; `silent` exits 0; `busy` writes `<name>.pid` and waits for another behavior; `suspended` stops itself, as
//! on Ctrl-Z, and goes on as `ok`; `typing` writes `<name>.pid` and says which lines it reads, as an interactive CLI,
//! until `quit <code>`. Of these `stop-self`, `stop-group` and `stop-group-hard` stop it as CLIs do that read Ctrl-Z as a
//! key, and after `hold` the Ctrl-Z of the terminal does not stop it. `counting` writes `<name>.pid` and, until it has
//! another behavior, to `<name>.counts` how often its handlers of SIGHUP, SIGINT, SIGQUIT, SIGTERM, SIGUSR1 and SIGUSR2 ran.
//! Its arguments are in `<name>.ran` then, which no later check of the sign-in replaces.
//! As Codex (`CODEX_HOME` set) it speaks `app-server` and `exec --json`, honors `ok` and `limited`, and records
//! every byte it writes to stdout in `<name>.out` and every byte `app-server` reads in `<name>.raw`. While `busy`,
//! `exec --json` has named its session and does not end. Both honor `working`. `<name>.limits` holds the answer to
//! `account/rateLimits/read`, with the id supplied by the request, and while `<name>.no-limits` exists none comes.
//! `FAKE_HOLD_RATE_LIMITS` makes this reply wait while `<name>.limits.hold` exists, marking `<name>.limits.held`.
//! `app-server` opens a thread per
//! `thread/start`, `thread/fork` and `thread/resume` ([`CodexThread`]), and none for a thread that
//! `$FAKE_DIR/<thread>.missing` names. In a thread opened so, also while `limited`, a turn whose text is
//! `wait` stays open until a `turn/steer` and one whose text is `ask` until the host answers its question, `fail` fails, `background`
//! leaves a command that runs until `$FAKE_DIR/command-done` exists, `spawn` leaves a finished multi-agent v2 subagent, named
//! in `<thread>.parent`, and `spawn spawn` one that has a subagent too. As Codex, it takes no goal and no setting for
//! those. It opens one only under its open parent, as that is then but with the service tier of the chat at the top, and
//! only when the account had it in `<name>.subagents`
//! before the first chat of the family opened. An account notes one there that it starts or that `thread/read` names. Every
//! other request is served meanwhile.
//! `turn/start` in a thread it has not opened fails. While `$FAKE_DIR/<name>.slow` exists, it writes `<name>.starting` and
//! holds back its answer to `initialize`, and while `<name>.slow-list` exists the one to `model/list`. `broken` ends it there, and `lossy` never changes a setting. Each account keeps
//! the goals of its threads in `<name>.goals`, and while `$FAKE_DIR/<name>.goalless` exists, goals are turned off there. While
//! `$FAKE_DIR/<name>.lingers` exists, it writes `<name>.lingering` and does not end with its input. A server for a host,
//! and not for a check, holds a lock on `$FAKE_DIR/serving` while it lives, and notes in `overlap` that another one did.
//! `<name>.routes` lists what would send that start to another address or sign it in as someone else, one name per line:
//! from `config.toml`, the `-p` profile's file, each `-c` and the environment. When `$FAKE_DIR/saved_provider` exists, it
//! names the provider of every saved session, and `exec resume` with a `-c model_provider` or a profile that picks another
//! one fails, as in Codex 0.179.
//! As Antigravity (named `agy`, or given `--app_data_dir`) its home is that flag resolved against `--gemini-dir` or
//! `~/.gemini`; it answers `usage --json` (`spent` as a full five-hour window, `signed-out` with an error),
//! `conversations list`, print mode and `acp`, where it can load two sessions only, and writes
//! `DBUS_SESSION_BUS_ADDRESS` to `<name>.env`, with a line `CLOUD_CODE_URL` when that is set.
//! `$FAKE_DIR/<name>.models`, when present, holds the models of the account's plan as `agy models` prints them, an id, a tab
//! and a name per line. Both CLIs list and take only these then, and note in `<name>.lists` that they listed them. Codex uses
//! the ids alone. `agy models` leaves `<name>.args` alone. `offline` Codex lists them too, as it does with what it has cached or ships with.
//! `$FAKE_DIR/<name>.refuses`, when present, holds ids, one per line, that the account's CLI refuses, whether it lists them or
//! not. With `<name>.api-key` Codex has an API key and lists the models it ships with. `<name>.fails` holds the message that
//! every turn of Codex fails with. `listless` is `agy` while its own model list fails: it refuses every model then.
//! What both print for a refused model was captured from codex 0.180.0 and agy 1.6.3 with a server of our own. As Codex
//! does, the stand-in keeps each session's last turn, in `$FAKE_DIR/<session>.turn`, and resumes a session on the model of
//! that turn unless its arguments name another. Each time it is asked for that turn it notes so in `<name>.asked`.
//! `FAKE_VERSION_GATE` makes a Claude Code `--version` write `<gate>.asked` and wait for `<gate>.open`.
//! `FAKE_LOGIN_OPEN` keeps `auth login` and `login` open until `$FAKE_DIR/login-done` exists. While `$FAKE_DIR/<name>.hold`
//! exists, `auth status` and `account/read` hold back the answer they have. They keep a lock on `<name>.working`, write
//! `<name>.held` first and `<name>.answered` once they go on.
//! `FAKE_IGNORE_APP_DATA_DIR` makes it behave like an agy that ignores the flag.
//! Whatever it waits for, it ends once `$FAKE_DIR` is gone: a test that failed gives it nothing more. Until then it holds a
//! shared lock on the file `alive` next to `$FAKE_DIR`.

use std::env;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const REJECTED: &str = include_str!("../fixtures/rate_limit_rejected.json");
const ASSISTANT_LIMIT: &str = include_str!("../fixtures/assistant_limit.json");
const RESULT_LIMIT: &str = include_str!("../fixtures/result_limit.json");
const CODEX_TURN_STARTED: &str = r#"{"method":"turn/started","params":{"threadId":"t","turn":{"id":"u","items":[],"status":"inProgress"}}}"#;
const CODEX_TURN_COMPLETED: &str = r#"{"method":"turn/completed","params":{"threadId":"t","turn":{"id":"u","status":"completed"}}}"#;
const CODEX_UPDATED: &str = include_str!("../fixtures/codex_rate_limits_updated.json");
const CODEX_REACHED: &str = include_str!("../fixtures/codex_rate_limits_reached.json");
const CODEX_ERROR_LIMIT: &str = include_str!("../fixtures/codex_error_usage_limit.json");
const CODEX_EXEC_ERROR: &str = include_str!("../fixtures/codex_exec_error.json");
const CODEX_EXEC_FAILED: &str = include_str!("../fixtures/codex_exec_turn_failed.json");
const CODEX_THREAD: &str = "01a2a402-0000-7000-8000-000000000001";
/// The thread of the turns that name no opened one.
const CODEX_UNOPENED: &str = "t";
const NO_CREDENTIAL: &str = include_str!("../fixtures/claude_no_credential.jsonl");
const LOGIN_EXPIRED: &str = include_str!("../fixtures/claude_login_expired.jsonl");
const UNAUTHORIZED: &str = include_str!("../fixtures/claude_unauthorized.jsonl");
const CODEX_REVOKED: &str = "Your access token could not be refreshed because your refresh token was revoked. Please log out and sign in again.";
const CODEX_NO_CREDENTIAL: &str = "unexpected status 401 Unauthorized: Missing bearer or basic authentication in header, url: https://api.example.com/v1/responses";
const CODEX_OFFLINE: &str = "workspace routing discovery failed";
const AGY_NO_LOGIN: &str =
    "Error: Please sign in to view account usage. Launch the CLI without arguments to sign in.";
const AGY_NO_MODELS: &str = "Fetching available models...
Error: Please sign in to view available models. Launch the CLI without arguments to sign in.";
const AGY_LOG_TOKEN: &str = "I1223 17:55:32.982661     326 keyring.go:60] keyringAuth: loaded token, expiry=2020-01-01 00:00:00 +0000 UTC expired=true";
const AGY_LOG_REVOKED: &str = r#"I1223 17:55:32.998481     326 keyring.go:73] keyringAuth: saved token invalid: oauth2: "invalid_grant" "Token has been expired or revoked.""#;
const AGY_LOG_OFFLINE: &str = "W1223 17:55:32.309247     353 keyring.go:71] keyringAuth: token validation failed due to network error (token may still be valid)";
const AGY_USAGE: &str = include_str!("../fixtures/antigravity_usage.json");
const AGY_RESULT_LIMIT: &str = include_str!("../fixtures/antigravity_result_limit.json");
const AGY_RESULT_DISABLED: &str = include_str!("../fixtures/antigravity_result_disabled.json");
const AGY_RESULT_NO_LOGIN: &str = r#"{"conversation_id":"","status":"ERROR","response":"","error":"authentication failed or timed out","num_turns":0}"#;
const AGY_LIMIT: &str = "You have exhausted your quota on this model.";
const AGY_INDIVIDUAL_QUOTA: &str = "Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 162h18m42s.";
const AGY_FLAG: &str = "--app_data_dir=";
const AGY_CONVERSATION: &str = "5f4f5ae2-9519-40ca-add4-f76886ed463d";
const AGY_LATER: &str = "7d1c0a52-90be-4f0e-8f0c-2b6f4e1f3a11";

/// Holds the lock that the sandbox waits for, and ends this process once `dir` is gone.
fn end_with(dir: &Path) {
    let dir = dir.to_owned();
    let alive = fs::File::open(dir.with_file_name("alive"));
    let held = alive.and_then(|file| file.lock_shared().map(|()| file));
    let gone = move || matches!(dir.try_exists(), Ok(false));
    if gone() {
        std::process::exit(1);
    }
    // `hold` keeps it off the main thread, so no other thread may take it either. The thread gets that from here,
    // because on a busy machine it can still be about to start when `hold` has been answered.
    #[cfg(unix)]
    let before = {
        use nix::sys::signal::{SigSet, SigmaskHow, Signal};
        SigSet::from(Signal::SIGTSTP).thread_swap_mask(SigmaskHow::SIG_BLOCK)
    };
    std::thread::spawn(move || {
        let _held = held;
        while !gone() {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        std::process::exit(1);
    });
    #[cfg(unix)]
    let _ = before.and_then(|mask| mask.thread_set_mask());
}

/// Writes the line, or several, at once. So what stands behind a quota error is there when the wrapper reads the error.
fn emit(line: &str) {
    let mut out = io::stdout().lock();
    let _ = out.write_all(format!("{}\n", line.trim_end()).as_bytes());
    let _ = out.flush();
}

fn append(path: &Path, text: &str) {
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{text}");
    }
}

fn flag_value(args: &[String], flag: &str) -> Option<String> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == flag {
            return iter.next().cloned();
        }
        if let Some(value) = arg.strip_prefix(&format!("{flag}=")) {
            return Some(value.to_owned());
        }
    }
    None
}

fn finish_ok(name: &str, session: &str, servers: &[String]) {
    emit(&answer(name, session, servers));
}

fn answer(name: &str, session: &str, servers: &[String]) -> String {
    let name = match servers {
        [] => name.to_owned(),
        servers => format!("{name} with {}", servers.join(", ")),
    };
    [
        format!(
            r#"{{"type":"assistant","message":{{"role":"assistant","content":[{{"type":"text","text":"ok from {name}"}}]}},"session_id":"{session}"}}"#
        ),
        format!(
            r#"{{"type":"result","subtype":"success","is_error":false,"result":"ok from {name}","session_id":"{session}","usage":{{"output_tokens":3}}}}"#
        ),
    ]
    .join("\n")
}

fn script_of(name: &str, dir: &Path) -> Option<String> {
    fs::read_to_string(dir.join(format!("{name}.script"))).ok()
}

fn models_of(name: &str, dir: &Path) -> Option<String> {
    fs::read_to_string(dir.join(format!("{name}.models"))).ok()
}

/// Whether the account's plan has the model of this id, name or, as `agy` takes it, id without its effort.
fn has_model(name: &str, dir: &Path, model: &str) -> bool {
    let refuses = fs::read_to_string(dir.join(format!("{name}.refuses"))).unwrap_or_default();
    if refuses.lines().any(|refused| refused == model) {
        return false;
    }
    models_of(name, dir).is_none_or(|models| {
        models.lines().any(|line| {
            let (id, shown) = line.split_once('\t').expect("an id and a name");
            let base = id.rsplit_once('-').map_or(id, |(base, _)| base);
            [id, shown, base].contains(&model)
        })
    })
}

fn behavior_of(name: &str, dir: &Path) -> String {
    fs::read_to_string(dir.join(format!("{name}.behavior")))
        .map(|text| text.trim().to_owned())
        .unwrap_or_else(|_| "ok".to_owned())
}

fn put(name: &str, dir: &Path, bytes: &[u8]) {
    let mut out = io::stdout().lock();
    let _ = out.write_all(bytes);
    let _ = out.flush();
    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(format!("{name}.out")))
    {
        let _ = file.write_all(bytes);
    }
}

fn put_line(name: &str, dir: &Path, line: &str) {
    put(name, dir, format!("{}\n", line.trim_end()).as_bytes());
}

fn merge(base: &mut toml::Table, over: toml::Table) {
    for (key, value) in over {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(base)), toml::Value::Table(over)) => merge(base, over),
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

/// As Codex 0.179 reads them: a later layer wins, tables of two layers merge, an empty `openai_base_url` is none, and a provider gets the
/// account's sign-in only with `requires_openai_auth`.
fn codex_routes(home: &Path, args: &[String]) -> Vec<String> {
    let file = |name: String| {
        fs::read_to_string(home.join(name))
            .ok()
            .and_then(|text| toml::from_str::<toml::Table>(&text).ok())
            .unwrap_or_default()
    };
    let mut config = file("config.toml".to_owned());
    if let Some(profile) = flag_value(args, "-p") {
        merge(&mut config, file(format!("{profile}.config.toml")));
    }
    let mut given = toml::Table::new();
    for pair in args.windows(2).filter(|pair| pair[0] == "-c") {
        let Some((key, text)) = pair[1].split_once('=') else {
            continue;
        };
        let value = toml::from_str::<toml::Table>(&format!("value = {text}"))
            .ok()
            .and_then(|mut table| table.remove("value"))
            .unwrap_or_else(|| toml::Value::String(text.to_owned()));
        // A later `-c` replaces what an earlier one set under its key.
        let mut table = &mut given;
        let mut path = key.split('.').peekable();
        while let Some(part) = path.next() {
            if path.peek().is_none() {
                table.insert(part.to_owned(), value);
                break;
            }
            table = table
                .entry(part)
                .or_insert_with(|| toml::Value::Table(toml::Table::new()))
                .as_table_mut()
                .expect("a table on the way to a key");
        }
    }
    merge(&mut config, given);
    let set = |key: &str, off: &str| {
        config
            .get(key)
            .is_some_and(|value| value.as_str() != Some(off))
    };
    let mut routes: Vec<String> = [
        ("openai_base_url", ""),
        ("model_provider", "openai"),
        ("chatgpt_base_url", "unset"),
        ("experimental_realtime_ws_base_url", "unset"),
        ("experimental_realtime_webrtc_call_base_url", "unset"),
    ]
    .into_iter()
    .filter(|(key, off)| set(key, off))
    .map(|(key, _)| key.to_owned())
    .collect();
    let providers = config
        .get("model_providers")
        .and_then(toml::Value::as_table);
    routes.extend(
        providers
            .into_iter()
            .flatten()
            .filter(|(_, provider)| {
                provider.get("requires_openai_auth") == Some(&toml::Value::Boolean(true))
            })
            .map(|(name, _)| name.clone()),
    );
    routes.extend(
        [
            "CODEX_ACCESS_TOKEN",
            "CODEX_AGENT_IDENTITY_AUTHAPI_BASE_URL",
            "CODEX_AUTHAPI_BASE_URL",
            "CODEX_REFRESH_TOKEN_URL_OVERRIDE",
            "CODEX_REVOKE_TOKEN_URL_OVERRIDE",
        ]
        .into_iter()
        .filter(|name| env::var_os(name).is_some())
        .map(str::to_owned),
    );
    routes
}

/// An open thread of the app server. As Codex 0.180, a thread that another process opens comes back with everything but its
/// sandbox and its name, only a turn writes its file, and only its own process knows its command.
struct CodexThread {
    id: String,
    live: serde_json::Value,
    name: serde_json::Value,
    /// The turn that stays open, and the host's question it waits for.
    turn: Option<(String, bool)>,
    command: bool,
}

impl CodexThread {
    fn open(id: String, params: &serde_json::Value) -> Self {
        let sandbox = match params["sandbox"].as_str() {
            Some("read-only") => "readOnly",
            _ => "dangerFullAccess",
        };
        Self {
            id,
            live: serde_json::json!({
                "approvalPolicy": "on-request", "cwd": "/work", "model": "m", "sandbox": {"type": sandbox},
                "runtimeWorkspaceRoots": ["/work", "/more"], "serviceTier": null}),
            name: serde_json::Value::Null,
            turn: None,
            command: false,
        }
    }

    /// What another process finds of the thread's settings.
    fn settings(&self, dir: &Path) -> PathBuf {
        dir.join(format!("{}.settings", self.id))
    }

    fn file(&self, dir: &Path) -> PathBuf {
        dir.join(format!("{}.jsonl", self.id))
    }

    fn shown(&self, dir: &Path) -> serde_json::Value {
        let status = if self.turn.is_some() {
            "active"
        } else {
            "idle"
        };
        let parent = codex_parent(dir, &self.id);
        serde_json::json!({
            "id": self.id, "name": self.name, "ephemeral": false, "path": self.file(dir), "status": {"type": status},
            "canAcceptDirectInput": parent.is_none(), "parentThreadId": parent})
    }

    /// What Codex answers to `method`, when it is about the thread's own state.
    fn answer(
        &mut self,
        dir: &Path,
        method: &str,
        params: &serde_json::Value,
        lossy: bool,
    ) -> Option<serde_json::Value> {
        Some(match method {
            "thread/start" | "thread/resume" => {
                let mut answer = self.live.clone();
                if let Some(provider) = params["modelProvider"].as_str() {
                    answer["modelProvider"] = provider.into();
                    answer["model"] = params["model"].clone();
                }
                answer["thread"] = self.shown(dir);
                answer
            }
            "thread/read" => serde_json::json!({"thread": self.shown(dir)}),
            "thread/backgroundTerminals/list" => {
                let runs = self.command && !dir.join("command-done").exists();
                let commands: Vec<_> = runs
                    .then(|| serde_json::json!({"command": "x"}))
                    .into_iter()
                    .collect();
                serde_json::json!({"data": commands, "nextCursor": null})
            }
            "thread/name/set" => {
                self.name = params["name"].clone();
                serde_json::json!({})
            }
            "thread/settings/update" => {
                if !lossy && params.get("sandboxPolicy").is_some() {
                    self.live["sandbox"] = params["sandboxPolicy"].clone();
                }
                if let Some(tier) = params.get("serviceTier") {
                    // Codex has no way back to the tier of a chat that never named one.
                    self.live["serviceTier"] = tier.as_str().unwrap_or("default").into();
                }
                if let Some(cwd) = params.get("cwd") {
                    let old = std::mem::replace(&mut self.live["cwd"], cwd.clone());
                    let mut roots: Vec<serde_json::Value> = Vec::new();
                    for root in self.live["runtimeWorkspaceRoots"]
                        .as_array()
                        .expect("roots")
                    {
                        let root = if *root == old { cwd } else { root };
                        if !roots.contains(root) {
                            roots.push(root.clone());
                        }
                    }
                    self.live["runtimeWorkspaceRoots"] = roots.into();
                }
                let mut saved = self.live.clone();
                saved.as_object_mut().expect("settings").remove("sandbox");
                fs::write(self.settings(dir), saved.to_string()).expect("save the settings");
                serde_json::json!({})
            }
            _ => return None,
        })
    }
}

/// The parent of a thread that is a multi-agent v2 subagent.
fn codex_parent(dir: &Path, thread: &str) -> Option<String> {
    fs::read_to_string(dir.join(format!("{thread}.parent"))).ok()
}

/// What Codex answers to a request for the goal of an opened thread.
fn codex_goal(name: &str, dir: &Path, request: &serde_json::Value) -> Option<serde_json::Value> {
    let method = request["method"].as_str()?.strip_prefix("thread/goal/")?;
    if dir.join(format!("{name}.goalless")).exists() {
        let error = serde_json::json!({"code": -32600, "message": "goals feature is disabled"});
        return Some(serde_json::json!({"id": request["id"], "error": error}));
    }
    let path = dir.join(format!("{name}.goals"));
    let saved = fs::read_to_string(&path).unwrap_or_default();
    let mut goals: serde_json::Value = serde_json::from_str(&saved).unwrap_or_default();
    let params = &request["params"];
    let thread = params["threadId"].as_str()?;
    if method != "get" && codex_parent(dir, thread).is_some() {
        return Some(serde_json::json!({"id": request["id"], "error": codex_no_input()}));
    }
    let result = match method {
        "get" => serde_json::json!({"goal": goals[thread]}),
        "set" => {
            goals[thread] = params.clone();
            serde_json::json!({"goal": params})
        }
        "clear" => serde_json::json!({"cleared": !goals[thread].take().is_null()}),
        _ => return None,
    };
    fs::write(path, goals.to_string()).expect("save the goals");
    Some(serde_json::json!({"id": request["id"], "result": result}))
}

fn codex_no_input() -> serde_json::Value {
    serde_json::json!({
        "code": -32600, "message": "direct app-server input is not allowed for multi-agent v2 sub-agents"})
}

/// `line`, which a fixture or a constant gives for one thread, for `thread` and its turn `turn` instead.
fn in_thread(line: &str, thread: &str, turn: &str) -> String {
    let mut line: serde_json::Value = serde_json::from_str(line).expect("a JSON line");
    let params = &mut line["params"];
    for (key, value) in [("threadId", thread), ("turnId", turn)] {
        if params.get(key).is_some() {
            params[key] = value.into();
        }
    }
    if params.get("turn").is_some() {
        params["turn"]["id"] = turn.into();
    }
    line.to_string()
}

/// What a turn in an opened thread prints before its end, on an account that is `limited` or not.
fn codex_turn(name: &str, dir: &Path, thread: &str, turn: &str, limited: bool) {
    let mut lines = vec![CODEX_UPDATED.to_owned()];
    if limited {
        lines.push(CODEX_REACHED.to_owned());
        // The reset of the full window in `CODEX_REACHED`, in UTC.
        let error = CODEX_ERROR_LIMIT.replace("Dec 9th, 2026 3:04 AM", "Jan 1st, 2100 12:00 AM");
        lines.push(in_thread(&error, thread, turn));
    } else {
        let params = serde_json::json!({
            "threadId": thread, "turnId": turn, "itemId": "i", "delta": format!("ok from {name}")});
        let delta = serde_json::json!({"method": "item/agentMessage/delta", "params": params});
        lines.push(delta.to_string());
        let item = serde_json::json!({"type": "agentMessage", "id": "i", "text": format!("ok from {name}")});
        let params = serde_json::json!({"threadId": thread, "turnId": turn, "item": item});
        let done = serde_json::json!({"method": "item/completed", "params": params});
        lines.push(done.to_string());
    }
    let done = in_thread(CODEX_TURN_COMPLETED, thread, turn);
    let mut done: serde_json::Value = serde_json::from_str(&done).expect("a JSON line");
    if limited {
        // Codex repeats the error here.
        let error: serde_json::Value = serde_json::from_str(&lines[2]).expect("a JSON line");
        done["params"]["turn"]["status"] = "failed".into();
        done["params"]["turn"]["error"] = error["params"]["error"].clone();
    }
    lines.push(done.to_string());
    for line in lines {
        put_line(name, dir, &line);
    }
}

/// What a turn in an opened thread prints before its end when the request to the model fails with `message`.
fn codex_failed_turn(name: &str, dir: &Path, thread: &str, turn: &str, message: &str) {
    let error = serde_json::json!({"message": message, "codexErrorInfo": "other"});
    let params = serde_json::json!({
        "error": error, "willRetry": false, "threadId": thread, "turnId": turn});
    let told = serde_json::json!({"method": "error", "params": params});
    put_line(name, dir, &told.to_string());
    let done = in_thread(CODEX_TURN_COMPLETED, thread, turn);
    let mut done: serde_json::Value = serde_json::from_str(&done).expect("a JSON line");
    done["params"]["turn"]["status"] = "failed".into();
    done["params"]["turn"]["error"] = error;
    put_line(name, dir, &done.to_string());
}

/// Why Codex 0.179 does not resume a session: only a `-c` or a profile counts as a request for a provider.
fn codex_resume_refusal(home: &Path, dir: &Path, args: &[String]) -> Option<String> {
    let saved = fs::read_to_string(dir.join("saved_provider")).ok()?;
    let named = args
        .windows(2)
        .any(|pair| pair[0] == "resume" && pair[1] != "--last");
    let argument = args
        .windows(2)
        .filter(|pair| pair[0] == "-c")
        .filter_map(|pair| pair[1].strip_prefix("model_provider="))
        .next_back()
        .map(|value| value.trim_matches('"').to_owned());
    let profile = || {
        let file = home.join(format!("{}.config.toml", flag_value(args, "-p")?));
        let table: toml::Table = toml::from_str(&fs::read_to_string(file).ok()?).ok()?;
        Some(table.get("model_provider")?.as_str()?.to_owned())
    };
    let asked = argument.or_else(profile)?;
    (named && asked != saved).then(|| {
        format!("Cannot change this thread's model provider from `{saved}` to `{asked}` on resume.")
    })
}

fn codex_app_server(name: &str, dir: &Path) -> i32 {
    let behavior = behavior_of(name, dir);
    let mut input = io::stdin().lock();
    let mut raw = Vec::new();
    let mut lists_models = false;
    let mut opened: Vec<CodexThread> = Vec::new();
    let subagents = dir.join(format!("{name}.subagents"));
    let mut known = String::new();
    let mut _serving = None;
    let mut turns = 0;
    while matches!(input.read_until(b'\n', &mut raw), Ok(n) if n > 0) {
        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(format!("{name}.raw")))
        {
            let _ = file.write_all(&raw);
        }
        let line = String::from_utf8_lossy(&std::mem::take(&mut raw)).into_owned();
        let line = line.trim_end_matches(['\n', '\r']).to_owned();
        append(&dir.join(format!("{name}.stdin")), &line);
        let request = serde_json::from_str::<serde_json::Value>(&line).unwrap_or_default();
        let params = &request["params"];
        let of_thread = opened
            .iter_mut()
            .find(|open| params["threadId"] == open.id.as_str());
        if let Some(thread) = &of_thread
            && request["method"] == "thread/resume"
            && let Some(path) = params["path"].as_str()
            && !path.is_empty()
            && Path::new(path) != thread.file(dir)
        {
            let error = serde_json::json!({"code": -32602, "message": "rollout path mismatch"});
            let answer = serde_json::json!({"id":request["id"], "error":error});
            put_line(name, dir, &answer.to_string());
            continue;
        }
        if of_thread.is_some()
            && let Some(answer) = codex_goal(name, dir, &request)
        {
            put_line(name, dir, &answer.to_string());
            continue;
        }
        if let Some(thread) = &of_thread
            && request["method"] == "thread/settings/update"
            && codex_parent(dir, &thread.id).is_some()
        {
            let answer = serde_json::json!({"id": request["id"], "error": codex_no_input()});
            put_line(name, dir, &answer.to_string());
            continue;
        }
        if let (Some(thread), Some(method)) = (of_thread, request["method"].as_str())
            && let Some(result) = thread.answer(dir, method, params, behavior == "lossy")
        {
            put_line(
                name,
                dir,
                &serde_json::json!({"id": request["id"], "result": result}).to_string(),
            );
            continue;
        }
        match request["method"].as_str() {
            None if request["id"] == "question" => {
                let asking = opened
                    .iter_mut()
                    .find(|open| matches!(open.turn, Some((_, true))));
                if let Some(thread) = asking {
                    let (turn, _) = thread.turn.take().expect("the turn that asks");
                    codex_turn(name, dir, &thread.id, &turn, behavior == "limited");
                }
            }
            Some("initialize") if behavior == "broken" => return 1,
            Some("initialize") => {
                if params["clientInfo"]["name"] != "harness-switch"
                    && let Ok(serving) = fs::File::create(dir.join("serving"))
                {
                    if serving.try_lock().is_err() {
                        append(&dir.join("overlap"), name);
                    }
                    _serving = Some(serving);
                }
                let slow = dir.join(format!("{name}.slow"));
                if slow.exists() {
                    append(&dir.join(format!("{name}.starting")), "initialize");
                }
                while slow.exists() {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                let answer =
                    serde_json::json!({"id": request["id"], "result": {"userAgent": "fake"}});
                put_line(name, dir, &answer.to_string());
            }
            Some("turn/interrupt") => put_line(
                name,
                dir,
                &serde_json::json!({"id": request["id"], "result": {}}).to_string(),
            ),
            Some("thread/loaded/list") => {
                let ids: Vec<_> = opened.iter().map(|open| open.id.as_str()).collect();
                let result = serde_json::json!({"data": ids, "nextCursor": null});
                put_line(
                    name,
                    dir,
                    &serde_json::json!({"id": request["id"], "result": result}).to_string(),
                );
            }
            Some("account/read") => {
                if !lists_models {
                    append(&dir.join(format!("{name}.checks")), "account/read");
                    hold(name, dir);
                }
                let error = match behavior.as_str() {
                    "revoked" => Some(CODEX_REVOKED),
                    "offline" => Some(CODEX_OFFLINE),
                    _ => None,
                };
                let account = (behavior != "signed-out").then(|| {
                    if has_api_key(name, dir) {
                        return serde_json::json!({"type": "apiKey"});
                    }
                    serde_json::json!({"type": "chatgpt", "email": "nobody@example.com", "planType": "plus"})
                });
                let answer = match error {
                    Some(message) => serde_json::json!({
                        "error": {"code": -32603, "message": message}, "id": request["id"]}),
                    None => serde_json::json!({
                        "id": request["id"], "result": {"account": account, "requiresOpenaiAuth": true}}),
                };
                put_line(name, dir, &answer.to_string());
            }
            Some("model/list") => {
                lists_models = true;
                append(&dir.join(format!("{name}.lists")), "model/list");
                while dir.join(format!("{name}.slow-list")).exists() {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                let models = models_of(name, dir).unwrap_or_default();
                let ids = models.lines().filter_map(|line| line.split_once('\t'));
                let data: Vec<_> = ids
                    .map(|(id, shown)| serde_json::json!({"id": id, "model": id, "displayName": shown}))
                    .collect();
                let data = match fs::read(dir.join(format!("{name}.catalog"))) {
                    Ok(bytes) => serde_json::from_slice(&bytes).expect("Codex model rows"),
                    Err(_) => data,
                };
                let answer = serde_json::json!({"id": request["id"], "result": {"data": data}});
                put_line(name, dir, &answer.to_string());
            }
            Some("thread/turns/list") => {
                append(&dir.join(format!("{name}.asked")), "thread/turns/list");
                let thread = request["params"]["threadId"].as_str().unwrap_or_default();
                let turn = last_turn(dir, thread);
                let answer = match turn {
                    Some(turn) => {
                        serde_json::json!({"id": request["id"], "result": {"data": [turn], "nextCursor": null}})
                    }
                    None => {
                        let message = format!("thread not loaded: {thread}");
                        serde_json::json!({"id": request["id"], "error": {"code": -32600, "message": message}})
                    }
                };
                put_line(name, dir, &answer.to_string());
            }
            Some("account/rateLimits/read") if dir.join(format!("{name}.no-limits")).exists() => {}
            Some("account/rateLimits/read") => {
                let mut answer = match fs::read(dir.join(format!("{name}.limits"))) {
                    Ok(bytes) => serde_json::from_slice(&bytes).expect("rate limits answer"),
                    Err(_) => serde_json::json!({"result": {"rateLimits": {}}}),
                };
                if env::var_os("FAKE_HOLD_RATE_LIMITS").is_some() {
                    hold(&format!("{name}.limits"), dir);
                }
                answer["id"] = request["id"].clone();
                put_line(name, dir, &answer.to_string());
            }
            Some("thread/goal/get") => put_line(
                name,
                dir,
                &serde_json::json!({"id": request["id"], "result": {"goal": null}}).to_string(),
            ),
            Some("thread/goal/set") => {
                let status = request["params"]["status"].as_str().unwrap_or("active");
                let goal = serde_json::json!({"threadId": "t", "objective": "o", "status": status});
                let answer = serde_json::json!({"id": request["id"], "result": {"goal": goal}});
                put_line(name, dir, &answer.to_string());
                if status == "active" {
                    // Codex goes on with a goal in another turn until it is reached.
                    for _ in 0..2 {
                        put_line(name, dir, CODEX_TURN_STARTED);
                        put_line(name, dir, CODEX_TURN_COMPLETED);
                    }
                }
            }
            Some("thread/read") => {
                let thread = params["threadId"].as_str().unwrap_or_default();
                let parent = codex_parent(dir, thread);
                if parent.is_some() {
                    append(&subagents, thread);
                }
                let shown = serde_json::json!({
                    "id": thread, "status": {"type": "notLoaded"}, "parentThreadId": parent});
                let answer = serde_json::json!({"id": request["id"], "result": {"thread": shown}});
                put_line(name, dir, &answer.to_string());
            }
            Some("thread/unsubscribe") => {
                let thread = params["threadId"].as_str().unwrap_or_default();
                opened.retain(|open| open.id != thread);
                let answer =
                    serde_json::json!({"id": request["id"], "result": {"status": "unsubscribed"}});
                put_line(name, dir, &answer.to_string());
                let closed =
                    serde_json::json!({"method": "thread/closed", "params": {"threadId": thread}});
                put_line(name, dir, &closed.to_string());
            }
            Some("thread/resume")
                if params["threadId"]
                    .as_str()
                    .is_some_and(|thread| dir.join(format!("{thread}.missing")).exists()) =>
            {
                let error = serde_json::json!({"code": -32600, "message": "no rollout found"});
                let answer = serde_json::json!({"id": request["id"], "error": error});
                put_line(name, dir, &answer.to_string());
            }
            Some(method @ ("thread/start" | "thread/resume" | "thread/fork")) => {
                // The answer to a fork is that of a new thread.
                let method = method.replace("fork", "start");
                let method = method.as_str();
                let thread = match request["params"]["threadId"].as_str() {
                    Some(thread) if method == "thread/resume" => thread.to_owned(),
                    _ => format!("01a2a402-0000-7000-8000-00000000010{}", opened.len()),
                };
                let parent = codex_parent(dir, &thread);
                let mut thread = CodexThread::open(thread, params);
                if let Some(parent) = parent {
                    let parent = opened.iter().find(|open| open.id == parent);
                    let Some(parent) = parent.filter(|_| known.contains(&thread.id)) else {
                        let error = serde_json::json!({
                            "code": -32600, "message": "cannot resume an unloaded multi-agent v2 sub-agent through its parent; resume the parent first, or use thread/read to inspect it"});
                        let answer = serde_json::json!({"id": request["id"], "error": error});
                        put_line(name, dir, &answer.to_string());
                        continue;
                    };
                    let mut top = parent;
                    while let Some(above) = codex_parent(dir, &top.id) {
                        let above = opened.iter().find(|open| open.id == above);
                        top = above.expect("an open parent");
                    }
                    thread.live = parent.live.clone();
                    thread.live["serviceTier"] = top.live["serviceTier"].clone();
                } else {
                    if let Ok(saved) = fs::read_to_string(thread.settings(dir)) {
                        let saved: serde_json::Value = serde_json::from_str(&saved).expect("json");
                        for (name, value) in saved.as_object().expect("settings") {
                            thread.live[name] = value.clone();
                        }
                    }
                    known = fs::read_to_string(&subagents).unwrap_or_default();
                }
                let result = thread.answer(dir, method, params, false);
                put_line(
                    name,
                    dir,
                    &serde_json::json!({"id": request["id"], "result": result}).to_string(),
                );
                opened.push(thread);
            }
            Some(method @ ("turn/start" | "turn/steer"))
                if request["params"]["threadId"]
                    .as_str()
                    .is_some_and(|thread| thread != CODEX_UNOPENED) =>
            {
                let thread = request["params"]["threadId"].as_str().unwrap_or_default();
                let Some(open) = opened.iter_mut().find(|open| open.id == thread) else {
                    let error = serde_json::json!({"code": -32600, "message": format!("thread not found: {thread}")});
                    let answer = serde_json::json!({"id": request["id"], "error": error});
                    put_line(name, dir, &answer.to_string());
                    continue;
                };
                if method == "turn/steer" {
                    open.turn = None;
                    let turn = request["params"]["expectedTurnId"]
                        .as_str()
                        .unwrap_or_default();
                    let answer =
                        serde_json::json!({"id": request["id"], "result": {"turnId": turn}});
                    put_line(name, dir, &answer.to_string());
                    codex_turn(name, dir, thread, turn, false);
                    continue;
                }
                turns += 1;
                let turn = format!("{name}-turn-{turns}");
                let started = serde_json::json!({"id": turn, "items": [], "status": "inProgress"});
                let answer = serde_json::json!({"id": request["id"], "result": {"turn": started}});
                put_line(name, dir, &answer.to_string());
                put_line(name, dir, &in_thread(CODEX_TURN_STARTED, thread, &turn));
                append(&open.file(dir), &turn);
                if let Some(policy) = params.get("sandboxPolicy") {
                    open.live["sandbox"] = policy.clone();
                }
                let refusal = params["model"]
                    .as_str()
                    .and_then(|model| codex_model_refusal(name, dir, model));
                match params["input"][0]["text"].as_str() {
                    text if text == Some("fail") || refusal.is_some() => {
                        let message = refusal.as_deref().unwrap_or("stream disconnected");
                        codex_failed_turn(name, dir, thread, &turn, message);
                    }
                    Some("wait") => open.turn = Some((turn, false)),
                    Some("ask") => {
                        let params = serde_json::json!({"threadId": thread, "turnId": turn});
                        let question = serde_json::json!({
                            "id": "question", "method": "item/tool/requestUserInput", "params": params});
                        put_line(name, dir, &question.to_string());
                        open.turn = Some((turn, true));
                    }
                    text => {
                        let background = text == Some("background");
                        open.command |= background;
                        let depth = text.map_or(0, |text| text.matches("spawn").count());
                        let spawns = depth > 0;
                        let live = open.live.clone();
                        let mut parent = thread.to_owned();
                        for _ in 0..depth {
                            let id = format!("01a2a402-0000-7000-8000-00000000010{}", opened.len());
                            let mut child = CodexThread::open(id, &serde_json::Value::Null);
                            child.live = live.clone();
                            append(&child.file(dir), "turn");
                            append(&subagents, &child.id);
                            fs::write(dir.join(format!("{}.parent", child.id)), &parent)
                                .expect("name the parent");
                            parent.clone_from(&child.id);
                            opened.push(child);
                        }
                        let limited = behavior == "limited" && !background && !spawns;
                        codex_turn(name, dir, thread, &turn, limited);
                    }
                }
            }
            Some("turn/start") if behavior == "working" => work(name, dir),
            Some("turn/start") => {
                put_line(name, dir, CODEX_TURN_STARTED);
                let failure = match behavior.as_str() {
                    "signed-out" | "keyless" => Some((
                        CODEX_NO_CREDENTIAL,
                        serde_json::json!({"httpConnectionFailed": {"httpStatusCode": 401}}),
                    )),
                    "revoked" => Some((CODEX_REVOKED, "unauthorized".into())),
                    "offline" => Some((CODEX_OFFLINE, "other".into())),
                    _ => None,
                };
                let model = request["params"]["model"].as_str();
                let refusal = model.and_then(|model| codex_model_refusal(name, dir, model));
                let refused = refusal.as_deref().map(|it| (it, "modelNotFound".into()));
                if let Some((message, info)) = failure.or(refused) {
                    let error = serde_json::json!({"method": "error", "params": {
                        "error": {"message": message, "codexErrorInfo": info},
                        "willRetry": false, "threadId": "t", "turnId": "u"}});
                    put_line(name, dir, &error.to_string());
                } else if let Some(script) = script_of(name, dir) {
                    script.lines().for_each(|line| put_line(name, dir, line));
                } else if behavior == "limited" {
                    put_line(name, dir, CODEX_UPDATED);
                    put_line(name, dir, CODEX_REACHED);
                    put_line(name, dir, CODEX_ERROR_LIMIT);
                } else {
                    put_line(name, dir, CODEX_UPDATED);
                    put_line(
                        name,
                        dir,
                        &format!(
                            r#"{{"method":"item/agentMessage/delta","params":{{"delta":"ok from {name}"}}}}"#
                        ),
                    );
                }
                put_line(name, dir, CODEX_TURN_COMPLETED);
            }
            _ => {}
        }
    }
    let lingers = dir.join(format!("{name}.lingers"));
    if lingers.exists() {
        append(&dir.join(format!("{name}.lingering")), "input ended");
    }
    while lingers.exists() {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    0
}

fn has_api_key(name: &str, dir: &Path) -> bool {
    dir.join(format!("{name}.api-key")).exists()
}

/// What Codex's service says of a model the account does not have.
fn codex_model_refusal(name: &str, dir: &Path, model: &str) -> Option<String> {
    let refusal = if has_api_key(name, dir) {
        format!("The model `{model}` does not exist or you do not have access to it.")
    } else {
        format!("The '{model}' model is not supported when using Codex with a ChatGPT account.")
    };
    (!has_model(name, dir, model)).then_some(refusal)
}

/// The turn that a start of Codex with a prompt runs.
struct CodexTurn {
    thread: String,
    model: Option<String>,
    failure: Option<String>,
}

fn last_turn(dir: &Path, thread: &str) -> Option<serde_json::Value> {
    let kept = fs::read(dir.join(format!("{thread}.turn"))).ok()?;
    serde_json::from_slice(&kept).ok()
}

impl CodexTurn {
    fn of(name: &str, dir: &Path, args: &[String]) -> Self {
        let resumed = args.iter().rposition(|arg| arg == "resume");
        let resumed = resumed.and_then(|at| args[at + 1..].iter().find(|it| it.len() == 36));
        let thread = resumed.cloned().unwrap_or_else(|| CODEX_THREAD.to_owned());
        let named = flag_value(args, "-m").or_else(|| {
            let settings = args.windows(2).filter(|pair| pair[0] == "-c");
            let mut models = settings.filter_map(|pair| pair[1].strip_prefix("model="));
            Some(models.next_back()?.trim_matches('"').to_owned())
        });
        let last = resumed.and_then(|thread| last_turn(dir, thread));
        let model = named.or_else(|| Some(last?["model"].as_str()?.to_owned()));
        let fails = fs::read_to_string(dir.join(format!("{name}.fails"))).ok();
        let refusal = || codex_model_refusal(name, dir, model.as_deref()?);
        Self {
            failure: fails.or_else(refusal),
            thread,
            model,
        }
    }

    fn keep(&self, dir: &Path, failure: Option<&str>) {
        let millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_millis());
        let now = millis / 1000;
        let id = format!("{millis:012x}");
        let turn = serde_json::json!({
            "id": format!("{}-{}-7000-8000-000000000001", &id[..8], &id[8..]),
            "status": if failure.is_some() { "failed" } else { "completed" },
            "error": failure.map(|message| serde_json::json!({"message": message, "codexErrorInfo": "other"})),
            "startedAt": now, "completedAt": now, "model": self.model,
        });
        let _ = fs::write(dir.join(format!("{}.turn", self.thread)), turn.to_string());
    }
}

/// `codex exec` without `--json`, and the interactive Codex, which shows the error and ends well once the user leaves.
fn codex_text(name: &str, dir: &Path, args: &[String]) -> i32 {
    let turn = CodexTurn::of(name, dir, args);
    turn.keep(dir, turn.failure.as_deref());
    let Some(failure) = turn.failure else {
        return plain(name);
    };
    eprintln!("ERROR: {failure}\nERROR: {failure}");
    i32::from(args.iter().any(|arg| arg == "exec"))
}

fn codex_exec_json(name: &str, dir: &Path, args: &[String]) -> i32 {
    let failure = match behavior_of(name, dir).as_str() {
        "signed-out" => {
            eprintln!("Error: Not logged in. Run `codex login` or set CODEX_API_KEY.");
            return 1;
        }
        "revoked" => Some(CODEX_REVOKED),
        "offline" => Some(CODEX_OFFLINE),
        "keyless" => Some(CODEX_NO_CREDENTIAL),
        _ => None,
    };
    let turn = CodexTurn::of(name, dir, args);
    let failure = failure.map(str::to_owned).or_else(|| turn.failure.clone());
    let thread = &turn.thread;
    put_line(
        name,
        dir,
        &format!(r#"{{"type":"thread.started","thread_id":"{thread}"}}"#),
    );
    turn.keep(dir, failure.as_deref());
    if let Some(message) = failure {
        for line in [
            serde_json::json!({"type": "error", "message": message}),
            serde_json::json!({"type": "turn.failed", "error": {"message": message}}),
        ] {
            put_line(name, dir, &line.to_string());
        }
        return 1;
    }
    let started = std::time::Instant::now();
    while behavior_of(name, dir) == "busy" && started.elapsed().as_secs() < 30 {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    if behavior_of(name, dir) == "working" {
        work(name, dir);
    }
    put(name, dir, b"warning \xff not json\n");
    if behavior_of(name, dir) == "limited" {
        put_line(name, dir, CODEX_EXEC_ERROR);
        put_line(name, dir, CODEX_EXEC_FAILED);
        return 1;
    }
    put_line(
        name,
        dir,
        &format!(
            r#"{{"type":"item.completed","item":{{"id":"item_0","type":"agent_message","text":"ok from {name}"}}}}"#
        ),
    );
    put_line(
        name,
        dir,
        r#"{"type":"turn.completed","usage":{"input_tokens":1}}"#,
    );
    put(name, dir, b"tail");
    0
}

fn claude_config() -> Option<PathBuf> {
    env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::home_dir().map(|home| home.join(".claude")))
}

fn check_week(home: &Path, args: &[String], settings: &str) -> i32 {
    let dir = home
        .parent()
        .and_then(Path::parent)
        .expect("scratch")
        .join("fake");
    end_with(&dir);
    let name = home.file_name().expect("account").to_string_lossy();
    note_token(&name, &dir);
    let config = claude_config().expect("private config");
    let cwd = env::current_dir().expect("private working directory");
    assert_eq!(
        config.parent().and_then(|p| p.canonicalize().ok()),
        cwd.canonicalize().ok()
    );
    assert_eq!(
        env::var_os("HOME").map(PathBuf::from).as_deref(),
        config.parent()
    );
    assert!(env::var_os("FAKE_DIR").is_none());
    assert!(!config.exists());
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(settings).expect("settings")["disableAllHooks"],
        true
    );
    for flag in ["--tools", "--setting-sources"] {
        assert_eq!(flag_value(args, flag).as_deref(), Some(""));
    }
    assert!(args.iter().any(|arg| arg == "--strict-mcp-config"));
    let mut input = io::stdin().lock().lines();
    let request = input.next().expect("one request").expect("read");
    append(&dir.join(format!("{name}.checks")), &request);
    let behavior = behavior_of(&name, &dir);
    if behavior == "wait" {
        while !dir.join("release").exists() {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    let request = serde_json::from_str(&request).expect("request");
    let Some(answer) = usage_answer(&name, &dir, &request) else {
        return 1;
    };
    let now = harness_switch::clock::rfc3339(harness_switch::clock::now());
    let answer = answer.replace("AS_OF", &now);
    if behavior == "truncated" {
        io::stdout()
            .write_all(answer.as_bytes())
            .expect("partial reply");
        return 0;
    }
    if behavior == "invalidate" {
        drop(input);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(io::stdin().lock().lines().next().is_none());
        });
        emit(r#"{"type":"system","subtype":"ui_invalidate"}"#);
        if rx
            .recv_timeout(std::time::Duration::from_millis(100))
            .is_ok()
        {
            return 0;
        }
        emit(&answer);
        assert!(rx.recv().expect("closed stdin"));
        return 0;
    }
    emit(&answer);
    if behavior != "no-reply" {
        assert!(input.next().is_none());
    }
    i32::from(behavior == "exit1")
}

fn usage_answer(name: &str, dir: &Path, request: &serde_json::Value) -> Option<String> {
    if request["request"]["subtype"] != "get_usage" {
        return None;
    }
    let cached = claude_config().map(|config| config.join("usage-cache"));
    let line = cached
        .and_then(|cache| fs::read_to_string(cache).ok())
        .or_else(|| fs::read_to_string(dir.join(format!("{name}.usage"))).ok())?;
    let id = format!(r#""request_id":{}"#, request["request_id"]);
    Some(line.replace(r#""request_id":"u1""#, &id))
}

/// Like Claude Code, takes the last `--settings` and the servers of every `--mcp-config`, which takes all values up to the
/// next flag. Each value is JSON or a file.
fn load(name: &str, dir: &Path) -> Result<Vec<String>, String> {
    let read = |value: &str| {
        if let Ok(inline @ serde_json::Value::Object(_)) = serde_json::from_str(value) {
            return Ok(inline);
        }
        let text = fs::read_to_string(value).map_err(|error| error.to_string())?;
        serde_json::from_str::<serde_json::Value>(&text).map_err(|error| error.to_string())
    };
    let args: Vec<String> = env::args_os()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let mut settings = None;
    let mut configs = Vec::new();
    let mut rest = args.iter().peekable();
    while let Some(arg) = rest.next() {
        if arg == "--settings" {
            settings = rest.next().map(String::as_str);
        } else if arg == "--mcp-config" {
            configs.extend(rest.next().map(String::as_str));
            while let Some(more) = rest.next_if(|next| !next.starts_with('-')) {
                configs.push(more);
            }
        } else if let Some(value) = arg.strip_prefix("--settings=") {
            settings = Some(value);
        } else if let Some(value) = arg.strip_prefix("--mcp-config=") {
            configs.push(value);
        }
    }
    let settings = settings.map(read).transpose()?;
    let mut servers = serde_json::Map::new();
    for config in configs {
        if let Some(more) = read(config)?["mcpServers"].as_object() {
            servers.extend(more.clone());
        }
    }
    let loaded = serde_json::json!({"settings": settings, "mcpServers": &servers});
    fs::write(dir.join(format!("{name}.loaded")), loaded.to_string())
        .map_err(|error| error.to_string())?;
    Ok(servers.keys().cloned().collect())
}

fn stream(name: &str, dir: &Path, args: &[String]) -> i32 {
    let servers = match load(name, dir) {
        Ok(servers) => servers,
        Err(error) => {
            eprintln!("Error: cannot load the settings or MCP servers: {error}");
            return 1;
        }
    };
    let session = flag_value(args, "--session-id")
        .or_else(|| flag_value(args, "--resume"))
        .unwrap_or_default();
    let behavior = behavior_of(name, dir);
    if behavior == "missing" && flag_value(args, "--resume").is_some() {
        eprintln!("No conversation found with session ID: {session}");
        return 1;
    }
    let mut copies = if behavior == "repeating" { 2 } else { 1 };
    let driven = flag_value(args, "--input-format").as_deref() == Some("stream-json");
    let mut input: Box<dyn BufRead> = if driven {
        Box::new(io::stdin().lock())
    } else {
        Box::new(&b"{\"type\":\"user\"}\n"[..])
    };
    while let Some(Ok(line)) = input.by_ref().lines().next() {
        append(&dir.join(format!("{name}.stdin")), &line);
        let request = line.contains(r#""type":"control_request""#);
        if request && (behavior != "limited" || !line.contains(r#""request_id":"open"#)) {
            let value = serde_json::from_str::<serde_json::Value>(&line).unwrap_or_default();
            let subtype = value["request"]["subtype"].as_str().unwrap_or_default();
            let mut response = serde_json::json!({
                "subtype": "success", "request_id": value["request_id"], "response": {}
            });
            match (behavior.as_str(), subtype) {
                (behavior, kind)
                    if kind == "unknown"
                        || behavior == "refusing"
                            && (kind == "set_permission_mode" || value["request_id"] == "open") =>
                {
                    response["subtype"] = "error".into();
                    response["error"] = "refused".into();
                }
                ("refusing", "mcp_set_servers") => {
                    response["response"] = serde_json::json!({
                        "added": [], "removed": [],
                        "errors": {"docs": "Blocked by enterprise policy (allowedMcpServers/deniedMcpServers)"}
                    });
                }
                ("stuck", "initialize") => stop_at_limit(name, &mut input),
                ("asking", "initialize") => {
                    emit(
                        r#"{"type":"control_request","request_id":"cli","request":{"subtype":"mcp_message","server_name":"host","message":{}}}"#,
                    );
                    if let Some(Ok(answer)) = input.by_ref().lines().next() {
                        append(&dir.join(format!("{name}.stdin")), &answer);
                    }
                }
                _ => {}
            }
            let answer = usage_answer(name, dir, &value).unwrap_or_else(|| {
                serde_json::json!({"type": "control_response", "response": response}).to_string()
            });
            for _ in 0..copies {
                emit(&answer);
            }
        } else if line.contains(r#""type":"user""#) {
            copies = 1;
            if let Some(config) = claude_config() {
                let projects = config.join("projects");
                let _ = fs::create_dir_all(&projects);
                append(&projects.join(format!("{session}.jsonl")), &line);
            }
            if behavior == "early" {
                emit(ASSISTANT_LIMIT);
                emit(RESULT_LIMIT);
                continue;
            }
            emit(&format!(
                r#"{{"type":"system","subtype":"init","session_id":"{session}","model":"fake"}}"#
            ));
            if let Some(script) = script_of(name, dir) {
                script.lines().for_each(emit);
                if !driven && ends_in_error(&script) {
                    return 1;
                }
                continue;
            }
            match behavior.as_str() {
                "limited" => {
                    emit(REJECTED);
                    emit(ASSISTANT_LIMIT);
                    emit(RESULT_LIMIT);
                }
                "partway" => stop_at_limit(name, &mut input),
                "working" => work(name, dir),
                "held" | "outlived" => {
                    if behavior == "outlived" {
                        let _ = env::current_exe().and_then(|exe| {
                            Command::new(exe)
                                .env("FAKE_LEFT_BY", name)
                                .stdin(Stdio::null())
                                .spawn()
                        });
                    }
                    let end = (0..3000).find_map(|_| {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                        fs::read_to_string(dir.join("end")).ok()
                    });
                    end.unwrap_or_default().lines().for_each(emit);
                }
                "interrupted" | "confirming" => {
                    let next = input.by_ref().lines().next();
                    let next = next.and_then(Result::ok).unwrap_or_default();
                    let next = serde_json::from_str::<serde_json::Value>(&next).unwrap_or_default();
                    let receipt = serde_json::json!({"type": "control_response", "response": {
                        "subtype": "success", "request_id": next["request_id"], "response": {}}});
                    let receipt =
                        usage_answer(name, dir, &next).unwrap_or_else(|| receipt.to_string());
                    let mut lines = vec![REJECTED, ASSISTANT_LIMIT, RESULT_LIMIT];
                    lines.insert(if behavior == "confirming" { 0 } else { 3 }, &receipt);
                    let lines: Vec<_> = lines.into_iter().map(str::trim_end).collect();
                    emit(&lines.join("\n"));
                }
                #[cfg(unix)]
                "stopping" => {
                    wait_for_sigterm();
                    emit(REJECTED);
                    emit(ASSISTANT_LIMIT);
                    emit(RESULT_LIMIT);
                    return 1;
                }
                "signed-out" => emit(NO_CREDENTIAL),
                "revoked" => emit(LOGIN_EXPIRED),
                "unauthorized" => emit(UNAUTHORIZED),
                "exit3" => {
                    finish_ok(name, &session, &servers);
                    return 3;
                }
                "die" => {
                    finish_ok(name, &session, &servers);
                    return die();
                }
                _ => finish_ok(name, &session, &servers),
            }
        }
    }
    0
}

fn ends_in_error(script: &str) -> bool {
    let last = script
        .lines()
        .last()
        .and_then(|line| serde_json::from_str::<serde_json::Value>(line).ok());
    last.is_some_and(|event| event["type"] == "result" && event["is_error"] == true)
}

fn json(name: &str, dir: &Path, args: &[String]) -> i32 {
    let session = flag_value(args, "--session-id")
        .or_else(|| flag_value(args, "--resume"))
        .unwrap_or_default();
    let script = script_of(name, dir).unwrap_or_else(|| match behavior_of(name, dir).as_str() {
        "signed-out" => NO_CREDENTIAL.to_owned(),
        "revoked" => LOGIN_EXPIRED.to_owned(),
        "unauthorized" => UNAUTHORIZED.to_owned(),
        "limited" => [REJECTED, ASSISTANT_LIMIT, RESULT_LIMIT].concat(),
        _ => answer(name, &session, &[]),
    });
    let events: Vec<_> = script.lines().collect();
    if is_verbose(args) {
        emit(&format!(
            r#"[{{"type":"system","subtype":"init","session_id":"{session}"}},{}]"#,
            events.join(",")
        ));
    } else {
        emit(events.last().expect("a result"));
    }
    i32::from(ends_in_error(&script))
}

/// `.claude.json` is in `CLAUDE_CONFIG_DIR`, else beside `~/.claude`.
fn is_verbose(args: &[String]) -> bool {
    let dir = env::var_os("CLAUDE_CONFIG_DIR").filter(|dir| !dir.is_empty());
    let saved = dir
        .map(PathBuf::from)
        .or_else(env::home_dir)
        .and_then(|dir| fs::read_to_string(dir.join(".claude.json")).ok())
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok());
    args.iter().any(|arg| arg == "--verbose") || saved.is_some_and(|saved| saved["verbose"] == true)
}

/// Works on for ten seconds whatever happens to its stdout, and holds a lock on `<name>.working` as long as it lives.
fn work(name: &str, dir: &Path) {
    let alive = fs::File::create(dir.join(format!("{name}.working")));
    let _held = alive.map(|file| file.lock().map(|()| file));
    emit("working");
    std::thread::sleep(std::time::Duration::from_secs(10));
}

/// Hits the limit with only the start of its further input read, and leaves a process behind that holds the rest.
fn stop_at_limit(name: &str, input: &mut impl BufRead) -> ! {
    let _ = input.fill_buf();
    let _ = env::current_exe().and_then(|exe| {
        Command::new(exe)
            .env("FAKE_LEFT_BY", name)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
    });
    emit(REJECTED);
    emit(ASSISTANT_LIMIT);
    emit(RESULT_LIMIT);
    loop {
        std::thread::park();
    }
}

fn left_behind(note: &Path, drain: &Path) {
    for _ in 0..3000 {
        if drain.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let mut rest = Vec::new();
    let _ = io::stdin().lock().read_to_end(&mut rest);
    let part = note.with_extension("part");
    let _ = fs::write(&part, rest);
    let _ = fs::rename(&part, note);
}

#[cfg(unix)]
fn die() -> i32 {
    let _ = nix::sys::signal::raise(nix::sys::signal::Signal::SIGTERM);
    1
}

#[cfg(not(unix))]
fn die() -> i32 {
    1
}

fn last_settings() -> serde_json::Value {
    let args: Vec<String> = env::args_os()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    args.iter()
        .enumerate()
        .rev()
        .find_map(|(at, arg)| match arg.strip_prefix("--settings") {
            Some("") => args.get(at + 1).cloned(),
            Some(rest) => rest.strip_prefix('=').map(str::to_owned),
            None => None,
        })
        .map(|value| fs::read_to_string(&value).unwrap_or(value))
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Record only whether the planted key arrived and survived Claude Code's settings.
fn note_token(name: &str, dir: &Path) {
    const KEY: &str = "CLAUDE_CODE_OAUTH_TOKEN";
    assert!(!env::args_os().any(|arg| arg.to_string_lossy().contains("planted-key-")));
    let expected = format!("planted-key-{name}");
    let token = env::var(KEY).ok();
    let settings = last_settings();
    let override_key = settings["env"]
        .as_object()
        .and_then(|env| env.iter().find(|(key, _)| key.eq_ignore_ascii_case(KEY)));
    let result = match token {
        None if override_key.is_none_or(|(_, value)| value == "") => "absent",
        Some(key) if key == expected && override_key.is_none() => "matched",
        _ => "wrong",
    };
    append(&dir.join(format!("{name}.token")), result);
}

/// Like Claude Code: `settings.json` in the config folder overrides the process environment, the last `--settings`
/// (inline JSON or a file) overrides both, and an empty value is no route.
fn routed() -> bool {
    const ROUTES: [&str; 4] = [
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_API_KEY",
        "apiKeyHelper",
    ];
    let config = claude_config()
        .and_then(|config| fs::read_to_string(config.join("settings.json")).ok())
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    let flag = last_settings();
    ROUTES.iter().any(|name| {
        let in_settings = |settings: &serde_json::Value| {
            let value = if *name == "apiKeyHelper" {
                &settings[name]
            } else {
                &settings["env"][name]
            };
            value.as_str().map(str::to_owned)
        };
        in_settings(&flag)
            .or_else(|| in_settings(&config))
            .or_else(|| env::var(name).ok())
            .is_some_and(|value| !value.is_empty())
    })
}

#[cfg(unix)]
fn settings_file_mode() -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    let args: Vec<String> = env::args_os()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let at = args.iter().rposition(|arg| arg == "--settings")?;
    let mode = fs::metadata(args.get(at + 1)?).ok()?.permissions().mode();
    Some(mode & 0o777)
}

#[cfg(unix)]
fn wait_for_sigterm() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let got = Arc::new(AtomicBool::new(false));
    let _ = signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&got));
    emit(r#"{"type":"system","subtype":"ready"}"#);
    while !got.load(Ordering::SeqCst) {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Counts the calls of its signal handlers. A flag that it looks at from time to time would show two of them as one.
#[cfg(unix)]
fn counting(name: &str, dir: &Path) {
    use nix::sys::signal::Signal;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let signals = [
        Signal::SIGHUP,
        Signal::SIGINT,
        Signal::SIGQUIT,
        Signal::SIGTERM,
        Signal::SIGUSR1,
        Signal::SIGUSR2,
    ];
    let counts = signals.map(|signal| {
        let count = Arc::new(AtomicUsize::new(0));
        let (calls, call) = io::pipe().expect("pipe");
        signal_hook::low_level::pipe::register(signal as i32, call).expect("handler");
        let counted = Arc::clone(&count);
        std::thread::spawn(move || {
            for _ in io::BufReader::new(calls).bytes() {
                counted.fetch_add(1, Ordering::SeqCst);
            }
        });
        count
    });
    let _ = fs::write(
        dir.join(format!("{name}.pid")),
        std::process::id().to_string(),
    );
    let started = std::time::Instant::now();
    while behavior_of(name, dir) == "counting" && started.elapsed().as_secs() < 60 {
        let now = counts
            .each_ref()
            .map(|count| count.load(Ordering::SeqCst).to_string());
        let whole = dir.join(format!("{name}.counting"));
        let _ = fs::write(&whole, now.join(" "));
        let _ = fs::rename(&whole, dir.join(format!("{name}.counts")));
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// The exit code of a start that ends before it says a thing.
#[cfg(unix)]
fn typing(name: &str, dir: &Path) -> i32 {
    use nix::sys::signal::{SigSet, Signal, kill, raise};
    let group = nix::unistd::Pid::from_raw(0);
    let _ = fs::write(
        dir.join(format!("{name}.pid")),
        std::process::id().to_string(),
    );
    emit(&format!("{name} reads"));
    for line in io::stdin().lines().map_while(Result::ok) {
        let _ = match line.trim() {
            "stop-self" => raise(Signal::SIGSTOP),
            "stop-group" => kill(group, Signal::SIGTSTP),
            "stop-group-hard" => kill(group, Signal::SIGSTOP),
            "hold" => SigSet::from(Signal::SIGTSTP).thread_block(),
            _ => Ok(()),
        };
        if let Some(code) = line.trim().strip_prefix("quit ") {
            return code.parse().unwrap_or(1);
        }
        emit(&format!("{name} got {}", line.trim()));
    }
    1
}

fn before_it_speaks(name: &str, dir: &Path, args: &[String]) -> Option<i32> {
    if !dir.as_os_str().is_empty() {
        let _ = fs::write(dir.join(format!("{name}.ran")), args.join("\n"));
    }
    match behavior_of(name, dir).as_str() {
        "failing" => {
            eprintln!("not signed in");
            return Some(3);
        }
        "silent" => return Some(0),
        #[cfg(unix)]
        "typing" => return Some(typing(name, dir)),
        #[cfg(unix)]
        "suspended" => {
            let _ = nix::sys::signal::raise(nix::sys::signal::Signal::SIGSTOP);
        }
        "busy" => {
            let pid = std::process::id().to_string();
            let _ = fs::write(dir.join(format!("{name}.pid")), pid);
            let started = std::time::Instant::now();
            while behavior_of(name, dir) == "busy" {
                if started.elapsed().as_secs() >= 30 {
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            return before_it_speaks(name, dir, args);
        }
        #[cfg(unix)]
        "counting" => counting(name, dir),
        _ => {}
    }
    None
}

fn plain(name: &str) -> i32 {
    let mut out = io::stdout().lock();
    let _ = out.write_all(format!("acct={name}\n").as_bytes());
    if routed() {
        let _ = out.write_all(b"route=inherited\n");
    }
    let _ = out.write_all(b"raw\x00\xff\n");
    let _ = out.flush();
    eprintln!("to-stderr");
    env::var("FAKE_EXIT")
        .ok()
        .and_then(|code| code.parse().ok())
        .unwrap_or(0)
}

/// Whether the CLI still has a sign-in of its own. It keeps one that only the network or a passing 401 holds back.
fn has_sign_in(name: &str, dir: &Path) -> bool {
    !["signed-out", "revoked"].contains(&behavior_of(name, dir).as_str())
}

fn hold(name: &str, dir: &Path) {
    let hold = dir.join(format!("{name}.hold"));
    if !hold.exists() {
        return;
    }
    let alive = fs::File::create(dir.join(format!("{name}.working"))).expect("lock file");
    alive.lock().expect("lock");
    append(&dir.join(format!("{name}.held")), "held");
    while hold.exists() {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    append(&dir.join(format!("{name}.answered")), "answered");
}

fn auth_status(name: &str, dir: &Path) -> i32 {
    append(&dir.join(format!("{name}.checks")), "auth status");
    let signed_in = has_sign_in(name, dir);
    hold(name, dir);
    println!("{{\n  \"loggedIn\": {signed_in},\n  \"authMethod\": \"none\"\n}}");
    i32::from(!signed_in)
}

fn login(dir: &Path, home: &Path, args: &[String]) -> i32 {
    append(
        &dir.join("login.txt"),
        &format!("home={}\nargs={}", home.display(), args.join(" ")),
    );
    while env::var_os("FAKE_LOGIN_OPEN").is_some() && !dir.join("login-done").exists() {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    env::var("FAKE_LOGIN_EXIT")
        .ok()
        .and_then(|code| code.parse().ok())
        .unwrap_or(0)
}

fn folded(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// agy reads its log flag before the subcommand only.
fn logs(args: &[String]) -> bool {
    let first = args.first();
    first.is_some_and(|arg| arg == "--log-file=/dev/stderr")
}

fn agy_home(raw: &[String]) -> (PathBuf, Vec<String>) {
    let gemini = flag_value(raw, "--gemini-dir").map_or_else(
        || PathBuf::from(env::var_os("HOME").unwrap_or_default()).join(".gemini"),
        PathBuf::from,
    );
    match raw.first().and_then(|arg| arg.strip_prefix(AGY_FLAG)) {
        Some(_) if env::var_os("FAKE_IGNORE_APP_DATA_DIR").is_some() => {
            (gemini.join("antigravity-cli"), raw[1..].to_vec())
        }
        Some(relative) => (folded(&gemini.join(relative)), raw[1..].to_vec()),
        None => (gemini.join("antigravity-cli"), raw.to_vec()),
    }
}

fn agy_conversations(home: &Path) -> i32 {
    println!("ID  SIZE  MODIFIED  STATUS  TITLE");
    for entry in fs::read_dir(home.join("conversations"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let path = entry.path();
        if let Some(stem) = path.file_stem() {
            println!("{}  0 B  -  idle  (untitled)", stem.to_string_lossy());
        }
    }
    0
}

fn agy_acp_at_once(name: &str) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static OPEN: AtomicBool = AtomicBool::new(false);
    std::thread::scope(|scope| {
        for line in io::stdin().lines().map_while(Result::ok) {
            scope.spawn(move || {
                let request: serde_json::Value = serde_json::from_str(&line).expect("json");
                let method = request["method"].as_str().unwrap_or_default();
                let mut answer = serde_json::json!({"jsonrpc": "2.0", "id": request["id"]});
                if method == "session/resume" {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    OPEN.store(true, Ordering::SeqCst);
                }
                if method.starts_with("session/") && !OPEN.load(Ordering::SeqCst) {
                    answer["error"] =
                        serde_json::json!({"code": -32002, "message": "Session not found"});
                } else {
                    answer["result"] = serde_json::json!({"ran": format!("ok from {name}")});
                }
                if method == "session/prompt" {
                    answer["result"]["stopReason"] = "end_turn".into();
                }
                emit(&answer.to_string());
            });
        }
    });
}

/// `agy acp`: answers every request. A prompt streams one update, then ends the turn. With `limited` or `disabled` it only
/// fails, with the quota error or the 403 as a JSON-RPC error (agy's changelog: a failed ACP turn reports its own
/// error, such as quota). With `partway` it streams an update before the quota error. `limited` never answers the ids
/// `open` and `open too`, and fails `session/list` with the quota error too. With a script it shows those lines for a
/// prompt and stops without an answer; `closing` does so once it has answered the id `open` and has the start of the next line,
/// and `leaving` once the whole line is there, which it never looks at. `repeating` shows them for a prompt, and again once the next line is there,
/// which it never looks at either. `stuck` answers nothing.
/// `asking` answers `authenticate` once the host has filled in a form about it, or fails it once the host cancels
/// either.
/// `scripted` does only what its script says. Line n of the script is for when it has read n lines, and names the lines
/// to answer and how, such as `4 ok, 3 refused`. `4 acts` does what line 4 asks, which it notes in `<account>.acts`, and
/// shows that in an update. `4 acts unseen` shows nothing. `4 fails` ends it as an answered prompt, with an error as its
/// text. `4 asks 43` shows a form about line 4 under the id 43, which `4 withdraws 43` takes back. `4 exits` ends the CLI.
/// `deaf` leaves each prompt and `session/list` open until the host cancels or closes something. Then the last one fails with
/// the quota error, which proves that the cancellation is there, and so does every later prompt.
/// `turns` shows its script for every prompt, with the prompt's id for `$ID`. For the line `wait` it reads the host's next line.
/// Like agy, it shows the history of a session it loads, which is in `<account>.history`.
/// `at-once` works on every request as soon as it has it, as agy 1.6.4 does, and takes a moment to open a session.
/// Only `session/new` answers with a session id, as in the ACP schema.
fn agy_acp(name: &str, dir: &Path) -> i32 {
    if behavior_of(name, dir) == "at-once" {
        agy_acp_at_once(name);
        return 0;
    }
    let mut input = io::stdin().lock();
    let mut prompt = serde_json::Value::Null;
    let mut cancelled = false;
    let mut ids = Vec::new();
    while let Some(Ok(line)) = input.by_ref().lines().next() {
        append(&dir.join(format!("{name}.stdin")), &line);
        let request = serde_json::from_str::<serde_json::Value>(&line).unwrap_or_default();
        let id = request["id"].clone();
        ids.push(id.clone());
        if behavior_of(name, dir) == "scripted" {
            let script = script_of(name, dir).unwrap_or_default();
            let answers = script.lines().nth(ids.len() - 1).unwrap_or_default();
            let mut lines = Vec::new();
            let mut exits = false;
            for (number, how) in answers.split(", ").filter_map(|it| it.split_once(' ')) {
                let id = &ids[number.parse::<usize>().expect("a line number") - 1];
                if how == "exits" {
                    exits = true;
                    break;
                }
                if let Some(shown) = how.strip_prefix("acts") {
                    append(&dir.join(format!("{name}.acts")), &id.to_string());
                    if shown.is_empty() {
                        lines.push(
                            serde_json::json!({"jsonrpc": "2.0", "method": "session/update",
                            "params": {"sessionId": AGY_CONVERSATION, "update": {
                                "sessionUpdate": "agent_message_chunk",
                                "content": {"type": "text", "text": "Added the line."}}}})
                            .to_string(),
                        );
                    }
                    continue;
                }
                if how == "fails" {
                    lines.push(
                        serde_json::json!({"jsonrpc": "2.0", "method": "session/update",
                        "params": {"sessionId": AGY_CONVERSATION, "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": {"type": "text", "text": "\n⚠ The model was not found.\n"}}}})
                        .to_string(),
                    );
                }
                if let Some(question) = how.strip_prefix("asks ") {
                    lines.push(format!(
                        r#"{{"jsonrpc":"2.0","method":"elicitation/create","params":{{"requestId":{id}}},"id":{question}}}"#
                    ));
                    continue;
                }
                if let Some(question) = how.strip_prefix("withdraws ") {
                    lines.push(format!(
                        r#"{{"jsonrpc":"2.0","method":"$/cancel_request","params":{{"requestId":{question}}}}}"#
                    ));
                    continue;
                }
                let message = if how == "quota" { AGY_LIMIT } else { how };
                let (key, end) = match how {
                    "ok" => ("result", serde_json::json!({})),
                    "ended" | "fails" => ("result", serde_json::json!({"stopReason": "end_turn"})),
                    "cancelled" => ("result", serde_json::json!({"stopReason": "cancelled"})),
                    "opened" => ("result", serde_json::json!({"sessionId": AGY_LATER})),
                    _ => (
                        "error",
                        serde_json::json!({"code": -32603, "message": message}),
                    ),
                };
                lines.push(serde_json::json!({"jsonrpc": "2.0", "id": id, key: end}).to_string());
            }
            if !lines.is_empty() {
                emit(&lines.join("\n"));
            }
            if exits {
                return 0;
            }
            continue;
        }
        if request["method"] == "session/load"
            && let Ok(history) = fs::read_to_string(dir.join(format!("{name}.history")))
        {
            emit(&history);
        }
        if request["method"] == "session/prompt" && behavior_of(name, dir) == "turns" {
            for shown in script_of(name, dir).unwrap_or_default().lines() {
                if shown == "wait" {
                    let mut next = String::new();
                    let _ = input.read_line(&mut next);
                    append(&dir.join(format!("{name}.stdin")), next.trim_end());
                } else {
                    emit(&shown.replace("$ID", &id.to_string()));
                }
            }
            continue;
        }
        let unanswered = match behavior_of(name, dir).as_str() {
            "stuck" => true,
            "limited" => id == "open" || id == "open too",
            _ => false,
        };
        if unanswered {
            continue;
        }
        let stop = || {
            emit(&script_of(name, dir)?);
            Some(1)
        };
        if request["method"] == "session/prompt" && behavior_of(name, dir) == "repeating" {
            stop();
            let _ = input.read_line(&mut String::new());
        }
        if request["method"] == "session/prompt"
            && let Some(code) = stop()
        {
            return code;
        }
        let reply = |result: serde_json::Value| {
            emit(&serde_json::json!({"jsonrpc": "2.0", "result": result, "id": id}).to_string());
        };
        let update = |session: &serde_json::Value, text: &str| {
            emit(
                &serde_json::json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                    "sessionId": session,
                    "update": {"sessionUpdate": "agent_message_chunk",
                               "content": {"type": "text", "text": format!("{text} from {name}")}}}})
                .to_string(),
            );
        };
        let fail = |message: &str| {
            emit(
                &serde_json::json!({"jsonrpc": "2.0", "id": id, "error": {
                    "code": -32603, "message": message}})
                .to_string(),
            );
        };
        let behavior = behavior_of(name, dir);
        if ["signed-out", "revoked", "offline"].contains(&behavior.as_str())
            && request["method"]
                .as_str()
                .is_some_and(|method| method.starts_with("session/"))
        {
            emit(
                &serde_json::json!({"jsonrpc": "2.0", "id": id, "error": {
                    "code": -32000, "message": "Authentication required"}})
                .to_string(),
            );
            continue;
        }
        if behavior == "deaf" {
            match request["method"].as_str() {
                Some("session/prompt") if cancelled => {
                    fail(AGY_LIMIT);
                    continue;
                }
                Some("session/prompt" | "session/list") => {
                    prompt = id.clone();
                    continue;
                }
                Some("$/cancel_request" | "session/cancel" | "session/close") => {
                    cancelled = true;
                    emit(&format!(
                        r#"{{"jsonrpc":"2.0","id":{prompt},"error":{{"code":-32603,"message":"{AGY_LIMIT}"}}}}"#
                    ));
                    continue;
                }
                _ => {}
            }
        }
        match request["method"].as_str() {
            Some("session/new") => reply(serde_json::json!({"sessionId": AGY_CONVERSATION})),
            Some("session/load" | "session/resume")
                if ![AGY_CONVERSATION, AGY_LATER]
                    .iter()
                    .any(|known| request["params"]["sessionId"] == *known)
                    || behavior_of(name, dir) == "refusing" =>
            {
                emit(
                    &serde_json::json!({"jsonrpc": "2.0", "id": id, "error": {
                        "code": -32002, "message": "Session not found"}})
                    .to_string(),
                );
            }
            Some("session/set_config_option" | "session/set_model")
                if ["value", "modelId"]
                    .iter()
                    .filter_map(|key| request["params"][*key].as_str())
                    .any(|model| !has_model(name, dir, model)) =>
            {
                let params = &request["params"];
                let model = params["value"].as_str().or(params["modelId"].as_str());
                let message = format!("Unknown model ID: {}", model.unwrap_or_default());
                emit(
                    &serde_json::json!({"jsonrpc": "2.0", "id": id, "error": {
                        "code": -32602, "message": message}})
                    .to_string(),
                );
            }
            Some("session/list") if behavior_of(name, dir) == "slow-list" => {
                std::thread::sleep(std::time::Duration::from_secs(11));
                reply(serde_json::json!({"sessions": []}));
            }
            Some("session/list") if behavior_of(name, dir) == "limited" => fail(AGY_LIMIT),
            Some("authenticate") if behavior_of(name, dir) == "asking" => {
                // agy writes the method of a request before the id.
                emit(&format!(
                    r#"{{"jsonrpc":"2.0","method":"elicitation/create","params":{{"requestId":{id},"message":"Which workspace?"}},"id":43}}"#
                ));
                let mut line = String::new();
                let _ = input.read_line(&mut line);
                append(&dir.join(format!("{name}.stdin")), line.trim_end());
                let next = serde_json::from_str::<serde_json::Value>(&line).unwrap_or_default();
                if next["id"] == 43 && next["result"]["action"] == "accept" {
                    reply(serde_json::json!({}));
                } else if next["result"]["action"] == "cancel"
                    || next["method"] == "$/cancel_request" && next["params"]["requestId"] == id
                {
                    fail("Request cancelled");
                }
            }
            Some("session/prompt") => {
                if behavior_of(name, dir) == "individual-quota" {
                    let session = &request["params"]["sessionId"];
                    emit(&serde_json::json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                        "sessionId": session,
                        "update": {"sessionUpdate": "agent_message_chunk",
                                   "content": {"type": "text", "text": format!("\n⚠ {AGY_INDIVIDUAL_QUOTA}\n")}}
                    }}).to_string());
                    reply(serde_json::json!({"stopReason": "end_turn"}));
                    continue;
                }
                let error = match behavior_of(name, dir).as_str() {
                    "limited" | "partway" => Some(AGY_LIMIT),
                    "disabled" => Some(
                        "PERMISSION_DENIED (code 403): This service has been disabled in this account for violation of Terms of Service.",
                    ),
                    _ => None,
                };
                let session = &request["params"]["sessionId"];
                if behavior_of(name, dir) == "partway" {
                    update(session, "partial");
                }
                if let Some(message) = error {
                    fail(message);
                } else {
                    update(session, "ok");
                    reply(serde_json::json!({"stopReason": "end_turn"}));
                }
            }
            Some("unknown") => emit(
                &serde_json::json!({"jsonrpc": "2.0", "id": id, "error": {
                    "code": -32601, "message": "Method not found"}})
                .to_string(),
            ),
            Some(_) if !id.is_null() => reply(serde_json::json!({})),
            _ => {}
        }
        if id == "open" && ["closing", "leaving"].contains(&behavior_of(name, dir).as_str()) {
            if behavior_of(name, dir) == "leaving" {
                let _ = input.read_line(&mut String::new());
            } else {
                let _ = input.read_exact(&mut [0; 9]);
            }
            if let Some(code) = stop() {
                return code;
            }
        }
    }
    0
}

/// In print mode `limited` ends with the quota error before the model has written anything, and so does `acting`, which has
/// worked on the prompt all the same and only notes that in `<account>.acts`. `partway` has done so too and ends once the
/// model has written. All but `ok` read their input to the end first.
fn agy(name: &str, dir: &Path, home: &Path, args: &[String]) -> i32 {
    let bus = env::var("DBUS_SESSION_BUS_ADDRESS").unwrap_or_default();
    let route = env::var_os("CLOUD_CODE_URL").map_or("", |_| "\nCLOUD_CODE_URL");
    let _ = fs::write(
        dir.join(format!("{name}.env")),
        format!("DBUS_SESSION_BUS_ADDRESS={bus}{route}"),
    );
    let behavior = behavior_of(name, dir);
    let logs = logs(args);
    let args = &args[usize::from(logs)..];
    if args.first().is_some_and(|arg| arg == "usage") {
        append(&dir.join(format!("{name}.checks")), "usage");
    }
    let signed_in = !["signed-out", "revoked", "offline"].contains(&behavior.as_str());
    if let Some(model) = flag_value(args, "--model")
        && (behavior == "listless" || !has_model(name, dir, &model))
    {
        let mut error = format!(
            "invalid model selection (--model \"{model}\" --effort \"\"): model {model} is not recognized as a known model or custom model in settings"
        );
        if behavior != "listless" {
            let listed = models_of(name, dir);
            let listed = listed
                .as_deref()
                .unwrap_or("gemini-helium-low\tGemini Helium (Low)");
            let names = listed.lines().filter_map(|line| line.split_once('\t'));
            error.push_str("\nAvailable models:");
            names.for_each(|(_, shown)| error.push_str(&format!("\n  {shown}")));
        }
        let result = serde_json::json!({
            "conversation_id": "", "status": "ERROR", "response": "", "error": error, "num_turns": 0});
        match flag_value(args, "--output-format").as_deref() {
            Some("json") => emit(&result.to_string()),
            Some("stream-json") => {
                emit(&serde_json::json!({"event": "result", "result": result}).to_string());
            }
            _ => {}
        }
        eprintln!("error: {error}");
        return 1;
    }
    match args.first().map(String::as_str) {
        None => login(dir, home, args),
        Some("conversations") => agy_conversations(home),
        Some("acp") => agy_acp(name, dir),
        Some("models") => {
            append(&dir.join(format!("{name}.lists")), "models");
            match models_of(name, dir).filter(|_| signed_in && behavior != "listless") {
                Some(models) => emit(&models),
                None => {
                    eprintln!("{AGY_NO_MODELS}");
                    return 1;
                }
            }
            0
        }
        Some("usage") if !signed_in => {
            if logs {
                let lines: &[&str] = match behavior.as_str() {
                    "revoked" => &[AGY_LOG_TOKEN, AGY_LOG_REVOKED],
                    "offline" => &[AGY_LOG_TOKEN, AGY_LOG_OFFLINE],
                    _ => &[],
                };
                lines.iter().for_each(|line| eprintln!("{line}"));
            }
            eprintln!("{AGY_NO_LOGIN}");
            1
        }
        Some("usage") if dir.join(format!("{name}.no-quota")).exists() => {
            eprintln!("Error: no quota summary is available for this account");
            1
        }
        Some("usage") if behavior == "spent" => {
            emit(&AGY_USAGE.replace(r#""remaining_fraction":0.58"#, r#""remaining_fraction":0"#));
            0
        }
        Some("usage") => {
            let own = fs::read_to_string(dir.join(format!("{name}.usage")));
            emit(own.as_deref().unwrap_or(AGY_USAGE));
            0
        }
        _ if args.iter().any(|arg| arg.contains("json")) => {
            if behavior != "ok" {
                let mut piped = Vec::new();
                let _ = io::stdin().lock().read_to_end(&mut piped);
                let _ = fs::write(dir.join(format!("{name}.stdin")), piped);
            }
            let conversation =
                flag_value(args, "--conversation").unwrap_or_else(|| AGY_CONVERSATION.to_owned());
            if args.iter().any(|arg| arg == "stream-json") {
                emit(&format!(
                    r#"{{"event":"init","conversation_id":"{conversation}"}}"#
                ));
            }
            if ["acting", "partway"].contains(&behavior.as_str()) {
                append(&dir.join(format!("{name}.acts")), "the prompt");
            }
            if behavior == "individual-quota" {
                emit(&AGY_RESULT_LIMIT.replace(AGY_LIMIT, AGY_INDIVIDUAL_QUOTA));
                return 1;
            }
            if ["limited", "acting"].contains(&behavior.as_str()) {
                emit(AGY_RESULT_LIMIT);
                return 1;
            }
            if behavior == "partway" {
                emit(&AGY_RESULT_LIMIT.replace(r#""output_tokens":0"#, r#""output_tokens":3"#));
                return 1;
            }
            if behavior == "disabled" {
                emit(AGY_RESULT_DISABLED);
                return 1;
            }
            if ["signed-out", "revoked", "offline"].contains(&behavior.as_str()) {
                emit(AGY_RESULT_NO_LOGIN);
                return 1;
            }
            emit(&format!(
                r#"{{"event":"result","result":{{"conversation_id":"{conversation}","status":"SUCCESS","response":"ok from {name}"}}}}"#
            ));
            0
        }
        _ => plain(name),
    }
}

fn main() {
    let raw: Vec<OsString> = env::args_os().skip(1).collect();
    let mut args: Vec<String> = raw
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    // Like Claude Code: a trailing `--settings` has no value, and a leading one may come before a subcommand.
    if args.last().is_some_and(|arg| arg == "--settings") {
        eprintln!("error: option '--settings <file-or-json>' argument missing");
        std::process::exit(1);
    }
    if args.first().is_some_and(|arg| arg == "--settings") {
        args.drain(..2.min(args.len()));
    }
    let dir = PathBuf::from(env::var_os("FAKE_DIR").unwrap_or_default());
    if !dir.as_os_str().is_empty() {
        end_with(&dir);
    }
    if let Ok(name) = env::var("FAKE_LEFT_BY") {
        return left_behind(&dir.join(format!("{name}.left")), &dir.join("drain"));
    }
    let program = env::args_os().next().map(PathBuf::from).unwrap_or_default();
    let is_agy = program.file_stem().is_some_and(|stem| stem == "agy")
        || args.first().is_some_and(|arg| arg.starts_with(AGY_FLAG));
    if is_agy {
        let (home, rest) = agy_home(&args);
        let name = home
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !dir.as_os_str().is_empty() && rest.first().is_none_or(|arg| arg != "models") {
            let _ = fs::write(dir.join(format!("{name}.args")), args.join("\n"));
        }
        let command = &rest[usize::from(logs(&rest))..];
        let other = [None, Some("conversations"), Some("usage")];
        let ended = (!other.contains(&command.first().map(String::as_str)))
            .then(|| before_it_speaks(&name, &dir, &args));
        let ended = ended.flatten();
        std::process::exit(ended.unwrap_or_else(|| agy(&name, &dir, &home, &rest)));
    }
    let codex_home = env::var_os("CODEX_HOME");
    let is_codex = codex_home.is_some();
    let mut command = args.as_slice();
    while let (true, [flag, _, rest @ ..]) = (is_codex, command)
        && flag == "-c"
    {
        command = rest;
    }
    if !is_codex && command == ["--setting-sources", "", "auth", "status"] {
        command = &command[2..];
    }
    let first = command.first().map(String::as_str);
    if !is_codex && first == Some("--version") {
        if env::var_os("FAKE_CHECK_TOKEN").is_some() {
            note_token("version", &dir);
        }
        if let Some(gate) = env::var_os("FAKE_VERSION_GATE").map(PathBuf::from) {
            let _ = fs::write(gate.with_extension("asked"), "");
            while !gate.with_extension("open").exists() {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        let version = env::var("FAKE_CLAUDE_VERSION").unwrap_or_else(|_| "2.1.332".to_owned());
        println!("{version} (Claude Code)");
        std::process::exit(0);
    }
    let config_dir = env::var_os("CLAUDE_CONFIG_DIR").filter(|dir| !dir.is_empty());
    let home = codex_home
        .or_else(|| env::var_os("CLAUDE_SECURESTORAGE_CONFIG_DIR").filter(|dir| !dir.is_empty()))
        .or_else(|| config_dir.clone())
        .map(PathBuf::from)
        .or_else(|| env::home_dir().map(|home| home.join(".claude")))
        .unwrap_or_default();
    let name = home
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !dir.as_os_str().is_empty() {
        if env::var_os("FAKE_CHECK_TOKEN").is_some() {
            note_token(&name, &dir);
        }
        let _ = fs::write(dir.join(format!("{name}.args")), args.join("\n"));
        let config = config_dir.map_or_else(
            || "unset".to_owned(),
            |dir| dir.to_string_lossy().into_owned(),
        );
        let _ = fs::write(dir.join(format!("{name}.config")), config);
        if is_codex {
            let routes = codex_routes(&home, &args).join("\n");
            let _ = fs::write(dir.join(format!("{name}.routes")), routes);
        }
        #[cfg(unix)]
        if let Some(mode) = settings_file_mode() {
            let _ = fs::write(
                dir.join(format!("{name}.settings-mode")),
                format!("{mode:o}"),
            );
        }
    }
    if args.iter().any(|arg| arg == "--no-session-persistence") && dir.as_os_str().is_empty() {
        std::process::exit(check_week(&home, &args, &raw[1].to_string_lossy()));
    }
    let code = if first == Some("auth") && command.get(1).is_some_and(|arg| arg == "status") {
        auth_status(&name, &dir)
    } else if matches!(first, Some("auth" | "login")) {
        login(&dir, &home, &args)
    } else if is_codex && first == Some("app-server") {
        codex_app_server(&name, &dir)
    } else if let (true, Some(refusal)) = (is_codex, codex_resume_refusal(&home, &dir, &args)) {
        eprintln!("Error: thread/resume: {refusal}");
        1
    } else if let Some(code) = (!is_codex || args.iter().any(|arg| arg == "resume"))
        .then(|| before_it_speaks(&name, &dir, &args))
        .flatten()
    {
        code
    } else if is_codex && args.iter().any(|arg| arg == "--json") {
        codex_exec_json(&name, &dir, &args)
    } else if is_codex && args.iter().any(|arg| arg == "exec" || arg == "resume") {
        codex_text(&name, &dir, &args)
    } else if args.iter().any(|arg| arg.contains("stream-json")) {
        stream(&name, &dir, &args)
    } else if flag_value(&args, "--output-format").as_deref() == Some("json") {
        json(&name, &dir, &args)
    } else {
        plain(&name)
    };
    std::process::exit(code);
}
