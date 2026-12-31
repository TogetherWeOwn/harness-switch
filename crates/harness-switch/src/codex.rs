//! The Codex adapter. Codex only picks its account at launch: its stream is observed for usage, for the limit error and
//! for the session `codex exec --json` runs. The chats of a plain `codex app-server` go on on another account in another process
//! ([`drain`]).
//!
//! Wire shapes come from the public `openai/codex` source at commit
//! 97c6e6c4d22fb45d7a84fb2a2a5610c244c639f7:
//! - `codex-rs/app-server-protocol/src/protocol/v2/account.rs`: `AccountRateLimitsUpdatedNotification`,
//!   `RateLimitSnapshot`, `RateLimitWindow` (camelCase, `usedPercent` 0..100, `resetsAt` unix seconds)
//!   and `GetAccountRateLimitsResponse`;
//! - `codex-rs/app-server-protocol/src/protocol/v2/notification.rs` and `thread_data.rs`:
//!   `ErrorNotification` and `TurnError` (`codexErrorInfo`, `willRetry`);
//! - `codex-rs/app-server-protocol/src/protocol/v2/shared.rs`: `CodexErrorInfo::UsageLimitExceeded`,
//!   serialized `usageLimitExceeded`;
//! - `codex-rs/app-server/src/outgoing_message.rs`: the serialized notification used as a fixture;
//! - `codex-rs/exec/src/exec_events.rs`: `ThreadEvent` (`thread.started`, `error`, `turn.failed`) for
//!   `codex exec --json`, which carries no usage numbers, only the limit error's message;
//! - `codex-rs/protocol/src/error.rs`: the limit message text and its per-model variant;
//! - `codex-rs/utils/home-dir/src/lib.rs` and `codex-rs/rollout/src/lib.rs`: `CODEX_HOME`,
//!   default `~/.codex`, and the `sessions` directory.
//!
//! Which of these are complete comes from tag `rust-v0.179.0`:
//! - The answer to `account/rateLimits/read` is. `backend-client/src/client.rs` builds it from one backend reply and merges
//!   nothing, and `tui/src/chatwidget/rate_limits.rs` lets "full account reads replace the display". Its
//!   `ordinaryUsageAllowed` is the backend's own word on whether the account can be used, null when it is not known
//!   (`app-server/src/request_processors/account_processor.rs`).
//! - `account/rateLimits/updated` is not. `v2/account.rs` calls it a "sparse rolling rate-limit update" to merge into the
//!   last read, and `codex-api/src/rate_limits.rs` makes one with neither window when a reply has no such headers.
//!
//! What Codex reads from `CODEX_HOME` comes from tag `rust-v0.177.3`: `login/src/auth/storage.rs` (the sign-in file, and a
//! keyring key hashed from the home path), `config/src/plugin_edit.rs` and `core/src/config/edit.rs` (writes follow a
//! symlinked `config.toml`), `codex-home/src/instructions/mod.rs` (`AGENTS.md`, `AGENTS.override.md`), the user layer's
//! config folder in `hooks/src/engine/discovery.rs`, `core/src/exec_policy.rs`, `ext/skills/src/host_roots.rs` and
//! `agent-roles/src/loader.rs` (`hooks.json`, `rules`, `skills`, `agents`), `core-plugin-common/src/installed.rs`
//! (`plugins/cache`), `exec-server/src/environment_toml.rs` (`environments.toml`) and `arg0/src/lib.rs` (`.env`).

mod catalog;
mod chats;
pub mod drain;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;

use crate::adapter::{
    self, Adapter, Check, HomeVia, IsPrompt, LastTurn, ModelList, SignIn, Signal, named_model,
};
use crate::clock::{self, MONTHS};
use crate::proc::Output;
use crate::rank;
use crate::rewrite::{LazyView, Line, View, field, number_field, string, string_field};
use crate::sessions::is_session_id;
use crate::usage::{Quota, UsageUpdate, Window};

pub static ADAPTER: Adapter = Adapter {
    name: "codex",
    program: "codex",
    home: HomeVia::Env("CODEX_HOME", turn_routes_off),
    route_env: &["OPENAI_BASE_URL", "OPENAI_API_KEY", "CODEX_API_KEY"],
    home_env: Some("CODEX_HOME"),
    builtin_home,
    shared_dirs: &["sessions"],
    caller_config: CALLER_CONFIG,
    // Checked against `codex login --help`: `codex login` signs in, `status` is its only subcommand.
    login_args: &["login"],
    account_free,
    supervise,
    settings_decide: |_| false,
    session_id_arg,
    prompts,
    model_arg,
    quota: |_| Quota::Main,
    shows_usage: |_| false,
    classify,
    served,
    one_shot: |args| matches!(positional(args), Some(("exec" | "e", _))),
    rewrite,
    switching: None,
    check: Check {
        // `codex login status` still says "Logged in" once the sign-in is revoked.
        args: &["app-server"],
        stdin: concat!(
            r#"{"id":1,"method":"initialize","params":{"clientInfo":{"name":"harness-switch","version":"1"}}}"#,
            "\n",
            r#"{"method":"initialized"}"#,
            "\n",
            r#"{"id":2,"method":"account/read","params":{}}"#,
            "\n",
            r#"{"id":4,"method":"account/rateLimits/read"}"#,
            "\n",
        ),
        reports_usage: true,
        sign_in,
    },
    models: Some(ModelList {
        args: &["app-server"],
        stdin: concat!(
            r#"{"id":1,"method":"initialize","params":{"clientInfo":{"name":"harness-switch","version":"1"}}}"#,
            "\n",
            r#"{"method":"initialized"}"#,
            "\n",
            r#"{"id":3,"method":"model/list","params":{"includeHidden":true}}"#,
            "\n",
            r#"{"id":2,"method":"account/read","params":{}}"#,
            "\n",
        ),
        listed,
    }),
    last_turn: Some(LastTurn {
        args: &["app-server"],
        stdin: ask_last_turn,
        ended: last_turn_ended,
    }),
};

/// The app server's answer to the request `id`, once all of it is there.
fn answer_to(output: &Output, id: i64) -> Option<Value> {
    output
        .stdout
        .split_inclusive(|&byte| byte == b'\n')
        .filter(|line| line.ends_with(b"\n"))
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .find(|line| line["id"] == id && line["method"].is_null())
}

/// Whether a check has its answers. The one for the usage can be an error, and a signed-out account has none to tell.
pub(crate) fn told_all(output: &Output) -> bool {
    match sign_in(output) {
        Some(SignIn::Gone) => true,
        Some(_) => answer_to(output, 4).is_some(),
        None => false,
    }
}

/// Only a full reading for the signed-in ChatGPT account can replace its windows. A limit counts without one.
pub(crate) fn checked_usage(output: &Output) -> Option<Signal> {
    let account = answer_to(output, 2)?;
    if account["result"]["account"]["type"] != "chatgpt" {
        return None;
    }
    let reading = full_reading(&answer_to(output, 4)?["result"]);
    matches!(reading, Signal::FullUsage { .. } | Signal::Rejected(_)).then_some(reading)
}

pub(crate) fn catalog_rows(output: &Output) -> Vec<Value> {
    let Some(mut page) = answer_to(output, 3) else {
        return Vec::new();
    };
    page["result"]["data"]
        .as_array_mut()
        .map(std::mem::take)
        .unwrap_or_default()
}

/// When Codex cannot ask its service, as without a network or with an API key, it lists the models it ships with, which say
/// nothing about the plan (`models-manager/src/manager.rs` at `rust-v0.179.0`). Without a network it cannot read the account
/// either.
fn listed(output: &Output) -> Option<BTreeMap<String, String>> {
    let (account, models) = (answer_to(output, 2)?, answer_to(output, 3)?);
    let from_plan = account["result"]["account"]["type"] == "chatgpt";
    let models = models["result"]["data"]
        .as_array()
        .filter(|_| from_plan)
        .into_iter()
        .flatten();
    let ids = models.filter_map(|model| model["model"].as_str());
    Some(ids.map(|id| (id.to_owned(), id.to_owned())).collect())
}

/// Codex answers this from the session's file, without a request to its service (seen in 0.180.0).
fn ask_last_turn(session: &str) -> String {
    let params = serde_json::json!({
        "threadId": session, "limit": 1, "sortDirection": "desc", "itemsView": "notLoaded"});
    let ask = serde_json::json!({"id": 2, "method": "thread/turns/list", "params": params});
    let hello = r#"{"id":1,"method":"initialize","params":{"clientInfo":{"name":"harness-switch","version":"1"}}}"#;
    format!("{hello}\n{}\n{ask}\n", r#"{"method":"initialized"}"#)
}

fn last_turn_ended(output: &Output) -> Option<(i64, Signal)> {
    let answer = answer_to(output, 2)?;
    let turn = &answer["result"]["data"][0];
    let end = match turn["status"].as_str() {
        Some("completed") => Signal::TurnEnd,
        Some("failed") => app_server_error(&turn["error"]),
        _ => Signal::Pass,
    };
    // Codex names the second it began in, so without its id the turn can be from the end of that second.
    let id = turn["id"].as_str().and_then(made_at);
    let began = id.or_else(|| Some(turn["startedAt"].as_i64()? * 1000 + 999));
    Some((began.unwrap_or_default(), end))
}

/// When Codex made this id, in milliseconds: a version 7 UUID begins with the time.
fn made_at(id: &str) -> Option<i64> {
    let (time, rest) = id.split_at_checked(13)?;
    let digits = time.replacen('-', "", 1);
    let is_v7 = digits.len() == 12 && rest.starts_with("-7");
    i64::from_str_radix(&digits, 16).ok().filter(|_| is_v7)
}

/// `-m` outranks a `-c model=`.
fn model_arg(args: &[OsString]) -> Option<String> {
    let mut settings = toml::Table::new();
    for setting in option_values(args, "-c", "--config") {
        set(&mut settings, setting);
    }
    adapter::model_arg(args).or_else(|| settings.get("model")?.as_str().and_then(named_model))
}

fn sign_in(output: &Output) -> Option<SignIn> {
    let answer = answer_to(output, 2)?;
    let result = &answer["result"];
    Some(
        // A check goes to Codex's own service, so there both mean the same.
        if matches!(
            answer_signal(&answer),
            Signal::SignedOut { .. } | Signal::Unauthenticated
        ) {
            SignIn::Gone
        } else if result["account"].is_object() || result["requiresOpenaiAuth"] == false {
            SignIn::Works
        } else {
            SignIn::Unknown
        },
    )
}

/// What Codex reads from its home besides the sign-in and its own state. Codex has no setting that moves only the
/// sign-in (its sign-in file and keyring key both follow `CODEX_HOME`), so an added account's home links these to the
/// caller's. Codex writes `config.toml` through a link. `.env` is left out: it can set a route.
const CALLER_CONFIG: &[&str] = &[
    "config.toml",
    "AGENTS.md",
    "AGENTS.override.md",
    "hooks.json",
    "rules",
    "skills",
    "agents",
    "plugins",
    "environments.toml",
];

fn account_free(args: &[OsString]) -> bool {
    matches!(
        args.first().and_then(|arg| arg.to_str()),
        Some("update" | "--version" | "-V")
    )
}

fn builtin_home() -> Option<PathBuf> {
    std::env::home_dir().map(|home| home.join(".codex"))
}

/// Variables that send the account's sign-in to another address or replace it. The caller's own account keeps them.
const ADDED_ROUTE_ENV: [&str; 5] = [
    "CODEX_ACCESS_TOKEN",
    "CODEX_AGENT_IDENTITY_AUTHAPI_BASE_URL",
    "CODEX_AUTHAPI_BASE_URL",
    "CODEX_REFRESH_TOKEN_URL_OVERRIDE",
    "CODEX_REVOKE_TOKEN_URL_OVERRIDE",
];

/// The settings in `config` that take an account to another address than Codex's own service. A provider gets the account's
/// sign-in only with `requires_openai_auth`, but then also when `model_provider` does not name it: a resumed session,
/// `--oss` or the host can pick it.
fn routes(config: &toml::Table) -> Vec<String> {
    const OWN_VALUES: [(&str, &str); 5] = [
        ("openai_base_url", ""),
        ("model_provider", "openai"),
        ("chatgpt_base_url", ""),
        ("experimental_realtime_ws_base_url", ""),
        ("experimental_realtime_webrtc_call_base_url", ""),
    ];
    let addresses = OWN_VALUES.iter().filter(|(key, own)| {
        config
            .get(*key)
            .is_some_and(|value| value.as_str() != Some(own))
    });
    let providers = config
        .get("model_providers")
        .and_then(toml::Value::as_table);
    let signed_in = providers.into_iter().flatten().filter(|(_, provider)| {
        provider
            .get("requires_openai_auth")
            .is_some_and(|value| value.as_bool() != Some(false))
    });
    addresses
        .map(|(key, _)| (*key).to_owned())
        .chain(signed_in.map(|(name, _)| format!("{PROVIDERS}{name}")))
        .collect()
}

const PROVIDERS: &str = "model_providers.";

/// The `-c` values that turn `routes` off. An empty `openai_base_url` is none to Codex. There is none for the other
/// addresses: an empty value stays in force and breaks each request, and their defaults are vendor hostnames, which this
/// source must not hold.
fn turned_off(routes: &[String]) -> Vec<String> {
    let mut settings: Vec<String> = [
        ("openai_base_url", "openai_base_url=\"\""),
        ("model_provider", "model_provider=\"openai\""),
    ]
    .into_iter()
    .filter(|(key, _)| routes.iter().any(|route| route == key))
    .map(|(_, setting)| setting.to_owned())
    .collect();
    let providers: Vec<_> = routes
        .iter()
        .filter_map(|route| route.strip_prefix(PROVIDERS))
        .map(|name| format!("{}={{requires_openai_auth=false}}", Value::from(name)))
        .collect();
    if !providers.is_empty() {
        // One table for them all: a second would replace it. Only a table can name a provider with a dot in its name.
        settings.push(format!("model_providers={{{}}}", providers.join(",")));
    }
    settings
}

/// The settings in the machine's `requirements.toml` that take an account to another address than Codex's own service or do
/// not allow that service (`config/src/model_provider_requirements.rs` at `rust-v0.179.0`). They outrank every config and
/// argument. What a `gateway` or a `config_server` sends the account to is only known once Codex has asked it.
fn policy_routes(policy: &toml::Table) -> Vec<String> {
    let mut found = routes(policy);
    for key in ["gateway", "config_server"] {
        if policy.contains_key(key) {
            found.push(key.to_owned());
        }
    }
    let own = toml::Value::from("openai");
    if policy.get(ALLOWED_PROVIDERS).is_some_and(|allowed| {
        !allowed
            .as_array()
            .is_some_and(|allowed| allowed.contains(&own))
    }) {
        found.push(ALLOWED_PROVIDERS.to_owned());
    }
    found
}

const ALLOWED_PROVIDERS: &str = "allowed_model_providers";

/// Puts one `-c key=value` into the layer of them, as Codex does: the value is TOML, else text, and it replaces what the
/// layer has under that key.
fn set(layer: &mut toml::Table, setting: &str) {
    let Some((key, text)) = setting.split_once('=') else {
        return;
    };
    let text = text.trim();
    let value = toml::from_str::<toml::Table>(&format!("value = {text}"))
        .ok()
        .and_then(|mut table| table.remove("value"))
        .unwrap_or_else(|| toml::Value::String(text.trim_matches(['"', '\'']).to_owned()));
    let (parents, name) = key.trim().rsplit_once('.').unwrap_or(("", key.trim()));
    let mut table = layer;
    for parent in parents.split('.').filter(|parent| !parent.is_empty()) {
        let entry = table
            .entry(parent)
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        if !entry.is_table() {
            *entry = toml::Value::Table(toml::Table::new());
        }
        let Some(inner) = entry.as_table_mut() else {
            return;
        };
        table = inner;
    }
    table.insert(name.to_owned(), value);
}

/// Lays one config layer over another: tables merge, any other value replaces the lower one.
fn lay_over(config: &mut toml::Table, layer: toml::Table) {
    for (key, value) in layer {
        match (config.get_mut(&key), value) {
            (Some(toml::Value::Table(lower)), toml::Value::Table(upper)) => lay_over(lower, upper),
            (_, value) => {
                config.insert(key, value);
            }
        }
    }
}

/// The values of an option in every form Codex's parser takes: `-c x`, `-cx`, `-c=x`, `--config x` and `--config=x`.
fn option_values<'a>(args: &'a [OsString], short: &str, long: &str) -> Vec<&'a str> {
    let mut values = Vec::new();
    let mut args = args.iter().map_while(|arg| match arg.to_str() {
        Some("--") => None,
        text => Some(text.unwrap_or_default()),
    });
    while let Some(arg) = args.next() {
        if arg == short || arg == long {
            values.extend(args.next());
        } else if let Some(value) = arg.strip_prefix(long) {
            values.extend(value.strip_prefix('='));
        } else if let Some(value) = arg.strip_prefix(short) {
            values.push(value.strip_prefix('=').unwrap_or(value));
        }
    }
    values
}

/// Codex's background server reads the config files itself, without the `-c` arguments of the start that brings it up.
fn starts_background_server(args: &[OsString]) -> bool {
    let has = |rest: &[OsString], names: &[&str]| {
        rest.iter().any(|arg| names.iter().any(|name| arg == name))
    };
    match positional(args) {
        Some(("app-server", rest)) => has(rest, &["daemon"]) && !has(rest, &["stop", "version"]),
        Some(("remote-control", rest)) => has(rest, &["start", "pair"]),
        _ => false,
    }
}

/// Where Codex on Linux and macOS keeps what holds for every user, from `config/src/loader` at `rust-v0.179.0`:
/// `config.toml`, `managed_config.toml`, which outranks `-c`, and the policy in `requirements.toml`, which outranks both.
const MACHINE_FOLDER: &str = "/etc/codex";

/// Codex reads its config from the account's home, which links the caller's, so a route in it would get the account's
/// sign-in. `-c` outranks the config files, and a later one outranks an earlier one. So what turns the routes off leads the
/// arguments, and a start whose config still has a route with all of them applied is refused. A start with no route keeps
/// its arguments: any `-c` makes the interactive Codex run without its background server.
///
/// A resumed session goes on with the provider it was saved with, and Codex refuses a `-c` that names another. So that start
/// is checked with `model_provider` turned off, but not given it: with `requires_openai_auth` off, the saved provider gets
/// no sign-in. A profile names a provider just as `-c` does, so there the setting stays.
fn turn_routes_off(command: &mut Command, home: &Path, args: &[OsString]) -> Result<(), String> {
    turn_routes_off_on(Path::new(MACHINE_FOLDER), command, home, args)
}

fn turn_routes_off_on(
    machine: &Path,
    command: &mut Command,
    home: &Path,
    args: &[OsString],
) -> Result<(), String> {
    let quoted = |keys: &[String]| format!("`{}`", keys.join("`, `"));
    let policy_file = machine.join("requirements.toml");
    let policy = config_file(&policy_file)?;
    let required = policy_routes(&policy);
    if !required.is_empty() {
        return Err(format!(
            "an added Codex account cannot start with {} in {}: this machine's policy would take the account to another \
             address than Codex's own service or does not allow that service, and harness-switch does not change it. Use \
             your own Codex account, or ask whoever manages this machine",
            quoted(&required),
            policy_file.display()
        ));
    }

    let mut config = config_file(&machine.join("config.toml"))?;
    lay_over(&mut config, config_file(&home.join("config.toml"))?);
    let mut profile_picks = false;
    for profile in option_values(args, "-p", "--profile") {
        let profile = config_file(&home.join(format!("{profile}.config.toml")))?;
        profile_picks |= profile.contains_key("model_provider");
        lay_over(&mut config, profile);
    }
    // Codex takes the first allowed provider when nothing picks one.
    if let Some(first) = policy.get(ALLOWED_PROVIDERS).and_then(|all| all.get(0)) {
        config.entry("model_provider").or_insert(first.clone());
    }
    let mut off = routes(&config);
    if !off.is_empty() && starts_background_server(args) {
        return Err(format!(
            "an added Codex account cannot start Codex's background server with {} in the Codex config: it would take the \
             account to another address than Codex's own service, and that server takes no argument that turns it off",
            quoted(&off)
        ));
    }

    let mut settings = turned_off(&off);
    let given = option_values(args, "-c", "--config");
    let mut arguments = toml::Table::new();
    for setting in settings.iter().map(String::as_str).chain(given) {
        set(&mut arguments, setting);
    }
    lay_over(&mut config, arguments);
    lay_over(
        &mut config,
        config_file(&machine.join("managed_config.toml"))?,
    );
    let left = routes(&config);
    if !left.is_empty() {
        return Err(format!(
            "an added Codex account cannot start with {} in the Codex config or a `-c` argument: it would take the \
             account to another address than Codex's own service, and harness-switch cannot turn it off",
            quoted(&left)
        ));
    }

    if resumes_saved_provider(args) && off.iter().any(|route| route == "model_provider") {
        if profile_picks {
            eprintln!(
                "harness-switch: with a profile that picks a provider, an added Codex account resumes only sessions saved \
                 on Codex's own service. For another session, leave out `-p` or use your own Codex account"
            );
        } else {
            off.retain(|route| route != "model_provider");
            settings = turned_off(&off);
        }
    }
    command.args(settings.iter().flat_map(|setting| ["-c", setting]));
    for name in ADDED_ROUTE_ENV {
        command.env_remove(name);
        if std::env::var_os(name).is_some() {
            off.push(name.to_owned());
        }
    }
    if !off.is_empty() {
        eprintln!(
            "harness-switch: turned off {} for this start, so the added Codex account's sign-in goes only to Codex's own service",
            quoted(&off)
        );
    }
    Ok(())
}

/// The config in `file`, empty when there is none. A file that cannot be read may hold a route.
fn config_file(file: &Path) -> Result<toml::Table, String> {
    let read = match std::fs::read_to_string(file) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(toml::Table::new()),
        Err(error) => Err(error.to_string()),
        // The parser's full message quotes the line, which can hold a key.
        Ok(text) => {
            toml::from_str(&text).map_err(|error: toml::de::Error| error.message().to_owned())
        }
    };
    read.map_err(|error| {
        format!(
            "cannot tell whether {} would take an added account to another address: {error}",
            file.display()
        )
    })
}

/// Options that take a separate value, from `codex --help`, `codex exec --help` and, but for a socket's `--ws-*`,
/// `codex app-server --help`.
const VALUE_FLAGS: [&str; 32] = [
    "-c",
    "--config",
    "--enable",
    "--disable",
    "--remote",
    "--remote-auth-token-env",
    "--env",
    "-i",
    "--image",
    "-m",
    "--model",
    "--local-provider",
    "-p",
    "--profile",
    "-s",
    "--sandbox",
    "-C",
    "--cd",
    "--add-dir",
    "-a",
    "--ask-for-approval",
    "--thread-source",
    "--cyber-access-program",
    "--output-schema",
    "--color",
    "-o",
    "--output-last-message",
    "--log-dir",
    "--startup-client-info",
    "--cloud-skills-snapshot",
    "--code-mode-host",
    "--listen",
];

/// The first argument that is no option, such as a subcommand, and what follows it.
fn positional(args: &[OsString]) -> Option<(&str, &[OsString])> {
    let mut at = 0;
    while let Some(arg) = args.get(at) {
        let text = arg.to_str()?;
        if text == "--" {
            return None;
        }
        if !text.starts_with('-') {
            return Some((text, &args[at + 1..]));
        }
        at += if VALUE_FLAGS.contains(&text) { 2 } else { 1 };
    }
    None
}

fn supervise(args: &[OsString]) -> bool {
    match positional(args) {
        Some(("app-server", _)) => true,
        Some(("exec" | "e", rest)) => rest.iter().any(|arg| arg == "--json"),
        _ => false,
    }
}

enum Resume<'a> {
    Exec(&'a [OsString]),
    Interactive(&'a [OsString]),
}

/// What follows `codex exec resume` or `codex resume`.
fn resume(args: &[OsString]) -> Option<Resume<'_>> {
    match positional(args)? {
        ("exec" | "e", rest) => match positional(rest)? {
            ("resume", rest) => Some(Resume::Exec(rest)),
            _ => None,
        },
        ("resume", rest) => Some(Resume::Interactive(rest)),
        _ => None,
    }
}

/// The session that a resume names, by its id or its name. `--last` does not say which it is.
fn named_session(resumed: &[OsString]) -> Option<&str> {
    if resumed.iter().any(|arg| arg == "--last") {
        return None;
    }
    positional(resumed).map(|(session, _)| session)
}

fn session_id_arg(args: &[OsString]) -> Option<String> {
    let (Resume::Exec(resumed) | Resume::Interactive(resumed)) = resume(args)?;
    named_session(resumed)
        .filter(|session| is_session_id(session))
        .map(str::to_owned)
}

/// Whether the session to resume can be one of any provider. `codex exec resume` without a named one looks only among those
/// of the provider Codex is set to, or starts a new one there (`resume_lookup_model_providers` in `exec/src/lib.rs`).
fn resumes_saved_provider(args: &[OsString]) -> bool {
    match resume(args) {
        Some(Resume::Exec(resumed)) => named_session(resumed).is_some(),
        Some(Resume::Interactive(_)) => true,
        None => false,
    }
}

/// The plain app server reads a request per line from stdin. With another `--listen` they come over a socket, and what a
/// subcommand such as `proxy` passes on need not be lines.
fn prompts(args: &[OsString]) -> Option<IsPrompt> {
    let ("app-server", rest) = positional(args)? else {
        return None;
    };
    let mut urls = rest.iter().enumerate().filter_map(|(at, arg)| {
        match arg.to_str()?.strip_prefix("--listen")? {
            "" => Some(rest.get(at + 1)?.to_str()?),
            url => url.strip_prefix('='),
        }
    });
    let plain = urls.all(|url| url == "stdio://") && positional(rest).is_none();
    plain.then_some(starts_turn)
}

fn starts_turn(line: &[u8]) -> bool {
    let method = Line::new(line).and_then(|line| string_field(line.root, "method"));
    matches!(method.as_deref(), Some("turn/start" | "review/start"))
}

/// The metered bucket that gates ordinary use. Snapshots of other buckets (a single model's cap) say nothing about the account.
const ACCOUNT_BUCKET: &str = "codex";

const LIMIT_MESSAGE_PREFIXES: [&str; 2] = [
    "You\u{2019}ve hit your usage limit",
    "You've hit your usage limit",
];

fn after_limit_prefix(message: &str) -> Option<&str> {
    LIMIT_MESSAGE_PREFIXES
        .iter()
        .find_map(|prefix| message.strip_prefix(prefix))
}

/// "You've hit your usage limit for <model>. Switch to another model now" leaves the account usable.
fn is_per_model_limit(message: &str) -> bool {
    after_limit_prefix(message).is_some_and(|rest| rest.starts_with(" for "))
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// How the message starts once a refresh was refused for good. The rest of the first says that the refresh token has
/// expired, was already used or was revoked. Codex says the second when the refusal names none of these, as with OAuth's
/// `invalid_grant` (`login/src/auth/manager.rs` at `rust-v0.180.0`). Any other failed refresh reads differently.
const REVOKED: &str = "Your access token could not be refreshed because your refresh token ";
const REFUSED: &str = "Your access token could not be refreshed. ";
/// Codex sends a request without a sign-in too, and gets this 401. One it gets with a sign-in can pass. A session on another
/// provider goes without the account's sign-in (`turn_routes_off`), so that provider can say this of an account that is
/// signed in.
const NO_CREDENTIAL: &str = "401 Unauthorized: Missing bearer or basic authentication in header";

fn sign_in_failure(message: &str) -> Option<Signal> {
    if message.starts_with(REVOKED) || message.starts_with(REFUSED) {
        Some(Signal::SignedOut { session: None })
    } else {
        message
            .contains(NO_CREDENTIAL)
            .then_some(Signal::Unauthenticated)
    }
}

/// What Codex's service says around the name of a model that the account does not have: the first with a ChatGPT sign-in, the
/// others with an API key. Other failures of a turn can name a model too, as when it has no capacity.
const MODEL_REFUSALS: [(&str, &str); 4] = [
    (
        "The '",
        "' model is not supported when using Codex with a ChatGPT account",
    ),
    (
        "The model `",
        "` does not exist or you do not have access to it",
    ),
    ("The requested model '", "' does not exist"),
    (" does not have access to model `", "`"),
];

fn model_refusal(message: &str) -> Option<Signal> {
    let named = MODEL_REFUSALS.iter().find_map(|(before, after)| {
        let (_, rest) = message.split_once(before)?;
        let (model, _) = rest.split_once(after)?;
        Some(model).filter(|model| !model.contains(['\'', '`', ' ']))
    });
    let model = named.filter(|model| !model.is_empty())?.to_owned();
    Some(Signal::ModelRefused { model })
}

const PARSE_MARKERS: [&[u8]; 13] = [
    b"model is not supported when using Codex",
    b"does not exist or you do not have access",
    b"The requested model '",
    b"does not have access to model",
    b"rateLimits",
    b"usageLimitExceeded",
    b"usage limit",
    b"thread.started",
    b"turn/started",
    b"requiresOpenaiAuth",
    REVOKED.as_bytes(),
    REFUSED.as_bytes(),
    NO_CREDENTIAL.as_bytes(),
];

fn classify(line: &[u8]) -> Signal {
    if !PARSE_MARKERS.iter().any(|marker| contains(line, marker)) {
        return Signal::Pass;
    }
    let Ok(value) = serde_json::from_slice::<Value>(line) else {
        return Signal::Pass;
    };
    match (value["method"].as_str(), value["type"].as_str()) {
        (Some("account/rateLimits/updated"), _) => snapshot_signal(&value["params"]["rateLimits"]),
        (Some("turn/started"), _) => Signal::TurnStart,
        (Some("error"), _) if value["params"]["willRetry"] != true => {
            app_server_error(&value["params"]["error"])
        }
        (None, None) => answer_signal(&value),
        (None, Some("thread.started")) => value["thread_id"]
            .as_str()
            .map_or(Signal::Pass, |id| Signal::SessionId(id.to_owned())),
        (None, Some("error")) => exec_error(value["message"].as_str()),
        (None, Some("turn.failed")) => exec_error(value["error"]["message"].as_str()),
        _ => Signal::Pass,
    }
}

/// `codex exec --json` shows its own warnings and errors as items too, of the type `error`.
fn served(line: &[u8]) -> bool {
    if !contains(line, b"turn.completed") && !contains(line, b"item.completed") {
        return false;
    }
    let event = serde_json::from_slice::<Value>(line).unwrap_or_default();
    let from_the_model = || {
        matches!(
            event["item"]["type"].as_str(),
            Some("agent_message" | "reasoning")
        )
    };
    event["type"] == "turn.completed" || event["type"] == "item.completed" && from_the_model()
}

/// An answer has no method and no type. Two requests matter here: `account/rateLimits/read` and `account/read`.
fn answer_signal(answer: &Value) -> Signal {
    let result = &answer["result"];
    if result["account"].is_null() && result["requiresOpenaiAuth"] == true {
        return Signal::SignedOut { session: None };
    }
    let failure = answer["error"]["message"]
        .as_str()
        .and_then(sign_in_failure);
    failure.unwrap_or_else(|| full_reading(result))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    limit_id: Option<String>,
    primary: Option<WindowInfo>,
    secondary: Option<WindowInfo>,
    rate_limit_reached_type: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WindowInfo {
    used_percent: Option<f64>,
    resets_at: Option<i64>,
    window_duration_mins: Option<i64>,
}

impl WindowInfo {
    fn window(&self) -> Option<Window> {
        Some(Window {
            minutes: self.window_duration_mins,
            ..Window::new(
                (self.used_percent? / 100.0).clamp(0.0, 1.0),
                self.resets_at?,
            )
        })
    }
}

fn snapshot_signal(snapshot: &Value) -> Signal {
    let Ok(snapshot) = Snapshot::deserialize(snapshot) else {
        return Signal::Pass;
    };
    if snapshot
        .limit_id
        .as_deref()
        .is_some_and(|id| id != ACCOUNT_BUCKET)
    {
        return Signal::Pass;
    }
    let windows: BTreeMap<String, Window> = [
        ("primary", &snapshot.primary),
        ("secondary", &snapshot.secondary),
    ]
    .into_iter()
    .filter_map(|(name, info)| Some((name.to_owned(), info.as_ref()?.window()?)))
    .collect();
    let update = UsageUpdate {
        windows,
        blocked_until: None,
    };
    if snapshot.rate_limit_reached_type.is_some() {
        Signal::Rejected(update)
    } else if update.windows.is_empty() {
        Signal::Pass
    } else {
        Signal::Usage(update)
    }
}

/// The answer to `account/rateLimits/read` names every window the account has. One without any window says nothing of them,
/// because Codex also prints that when its backend left the limits out. It can still say that the account cannot be used.
fn full_reading(result: &Value) -> Signal {
    let allowed = result["ordinaryUsageAllowed"].as_bool();
    let (update, limited) = match snapshot_signal(&result["rateLimits"]) {
        Signal::Usage(update) => (update, allowed == Some(false)),
        Signal::Rejected(update) => (update, true),
        _ if allowed == Some(false) => (UsageUpdate::default(), true),
        other => return other,
    };
    if update.windows.is_empty() {
        return Signal::Rejected(update);
    }
    Signal::FullUsage {
        update,
        limited,
        confirmed_usable: allowed == Some(true),
    }
}

fn app_server_error(error: &Value) -> Signal {
    let message = error["message"].as_str().unwrap_or_default();
    if let Some(failure) = sign_in_failure(message).or_else(|| model_refusal(message)) {
        failure
    } else if error["codexErrorInfo"] == "usageLimitExceeded" && !is_per_model_limit(message) {
        Signal::LimitReached {
            resets_at: None,
            session: None,
            request_id: None,
        }
    } else {
        Signal::Pass
    }
}

/// `codex exec --json` gives no error code, so the CLI's own limit message is the only signal.
fn exec_error(message: Option<&str>) -> Signal {
    if let Some(failure) = message.and_then(|it| sign_in_failure(it).or_else(|| model_refusal(it)))
    {
        failure
    } else if message.is_some_and(|m| after_limit_prefix(m).is_some() && !is_per_model_limit(m)) {
        Signal::LimitReached {
            resets_at: None,
            session: None,
            request_id: None,
        }
    } else {
        Signal::Pass
    }
}

/// The end of a turn repeats the text of the `error` before it, and a host can go by either.
fn ends_at_limit(bytes: &[u8]) -> bool {
    contains(bytes, b"turn/completed") && contains(bytes, b"usageLimitExceeded")
}

fn rewrite(bytes: &[u8], view: &LazyView) -> Option<Vec<u8>> {
    if !matches!(
        classify(bytes),
        Signal::Usage(_)
            | Signal::Rejected(_)
            | Signal::FullUsage { .. }
            | Signal::LimitReached { .. }
    ) && !ends_at_limit(bytes)
    {
        return None;
    }
    let mut line = Line::new(bytes)?;
    let root = line.root;
    let view = view();
    let message = match (
        string_field(root, "method").as_deref(),
        string_field(root, "type").as_deref(),
    ) {
        (Some("account/rateLimits/updated"), _) => {
            let snapshot = field(root, "params").and_then(|p| field(p, "rateLimits"));
            pool_snapshot(&mut line, snapshot, &view);
            None
        }
        (Some("error"), _) => field(root, "params")
            .and_then(|p| field(p, "error"))
            .and_then(|e| field(e, "message")),
        (Some("turn/completed"), _) => field(root, "params")
            .and_then(|p| field(p, "turn"))
            .and_then(|t| field(t, "error"))
            .and_then(|e| field(e, "message")),
        (None, None) => {
            let result = field(root, "result")?;
            pool_snapshot(&mut line, field(result, "rateLimits"), &view);
            let by_bucket = field(result, "rateLimitsByLimitId");
            pool_snapshot(
                &mut line,
                by_bucket.and_then(|b| field(b, ACCOUNT_BUCKET)),
                &view,
            );
            None
        }
        (None, Some("error")) => field(root, "message"),
        (None, Some("turn.failed")) => field(root, "error").and_then(|e| field(e, "message")),
        _ => None,
    };
    if let Some(message) = message {
        retime(&mut line, message, &view);
    }
    line.finish()
}

fn pool_snapshot(line: &mut Line, snapshot: Option<&RawValue>, view: &View) {
    let Some(snapshot) = snapshot else {
        return;
    };
    if string_field(snapshot, "limitId").is_some_and(|id| id != ACCOUNT_BUCKET) {
        return;
    }
    for name in ["primary", "secondary"] {
        let Some(window) = field(snapshot, name) else {
            continue;
        };
        let kind = rank::kind(name, number_field(window, "windowDurationMins"));
        if let Some(pooled) = view.pool.windows.get(kind) {
            line.set_integer(
                field(window, "usedPercent"),
                (pooled.used * 100.0).round() as i64,
            );
            line.set_integer(field(window, "resetsAt"), pooled.resets_at);
        }
    }
}

/// The time in an account-wide limit message reads this account's full window, the reset Codex itself reported.
fn retime(line: &mut Line, raw: &RawValue, view: &View) {
    let Some(until) = view.pool.all_out_until else {
        return;
    };
    let shown = view
        .own
        .windows
        .values()
        .filter(|window| window.used >= 1.0 && window.resets_at > view.now)
        .map(|window| window.resets_at)
        .max();
    let Some((shown, message)) = shown.zip(string(raw)) else {
        return;
    };
    if is_per_model_limit(&message) || after_limit_prefix(&message).is_none() {
        return;
    }
    if let Some((old, new)) = retry_text(&message, shown, until, view.now) {
        line.replace_within(raw, &old, &new);
    }
}

fn day_suffix(day: i64) -> &'static str {
    match (day, day % 10) {
        (11..=13, _) => "th",
        (_, 1) => "st",
        (_, 2) => "nd",
        (_, 3) => "rd",
        _ => "th",
    }
}

/// Codex's retry time in `message` ("try again at 3:04 AM." today, else "try again at Dec 9th, 2026 3:04 AM."),
/// which reads `shown`, and the same text for `until` in the same time zone.
fn retry_text(message: &str, shown: i64, until: i64, now: i64) -> Option<(String, String)> {
    let rest = &message[message.find("ry again at ")? + "ry again at ".len()..];
    let old = &rest[..rest.find('.')?];
    let (date, time) = match old.split_once(", ") {
        Some((month_day, year_time)) => {
            let (year, time) = year_time.split_once(' ')?;
            (Some((month_day, year.parse::<i64>().ok()?)), time)
        }
        None => (None, old),
    };
    let (hm, half) = time.split_once(' ')?;
    let pm = match half {
        "PM" => true,
        "AM" => false,
        _ => return None,
    };
    let (hour, minute) = hm.split_once(':')?;
    let (hour, minute) = (hour.parse::<i64>().ok()?, minute.parse::<i64>().ok()?);
    let date = match date {
        Some((month_day, year)) => {
            let (month, day) = month_day.split_once(' ')?;
            let month = MONTHS.iter().position(|name| *name == month)? as i64 + 1;
            let day = day
                .trim_end_matches(char::is_alphabetic)
                .parse::<i64>()
                .ok()?;
            Some((year, month, day))
        }
        None => None,
    };
    let new = clock::render_in_zone_showing(
        shown,
        now,
        until,
        |local, today| {
            local.date() == date.unwrap_or(today.date())
                && local.hour12() == (hour, pm)
                && local.minute == minute
        },
        |local, today| {
            let (hour, pm) = local.hour12();
            let time = format!(
                "{hour}:{:02} {}",
                local.minute,
                if pm { "PM" } else { "AM" }
            );
            match local.date() == today.date() {
                true => time,
                false => format!(
                    "{} {}{}, {} {time}",
                    local.month_name(),
                    local.day,
                    day_suffix(local.day),
                    local.year
                ),
            }
        },
    )?;
    Some((old.to_owned(), new))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::scratch::Scratch;

    const UPDATED: &str = include_str!("../tests/fixtures/codex_rate_limits_updated.json");
    const REACHED: &str = include_str!("../tests/fixtures/codex_rate_limits_reached.json");
    const OTHER_BUCKET: &str =
        include_str!("../tests/fixtures/codex_rate_limits_other_bucket.json");
    const READ_RESPONSE: &str = include_str!("../tests/fixtures/codex_rate_limits_response.json");
    const ERROR_LIMIT: &str = include_str!("../tests/fixtures/codex_error_usage_limit.json");
    const ERROR_PER_MODEL: &str =
        include_str!("../tests/fixtures/codex_error_per_model_limit.json");
    const ERROR_OTHER: &str = include_str!("../tests/fixtures/codex_error_other.json");
    const EXEC_ERROR: &str = include_str!("../tests/fixtures/codex_exec_error.json");
    const EXEC_FAILED: &str = include_str!("../tests/fixtures/codex_exec_turn_failed.json");
    const EXEC_PROSE: &str = include_str!("../tests/fixtures/codex_exec_prose.json");

    fn args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    fn window(used: f64, resets_at: i64) -> Window {
        Window::new(used, resets_at)
    }

    fn lasting(minutes: i64, window: Window) -> Window {
        Window {
            minutes: Some(minutes),
            ..window
        }
    }

    fn expected_windows(primary: f64, secondary: f64) -> UsageUpdate {
        let short = lasting(300, window(primary, 4_102_444_800));
        let week = lasting(10_080, window(secondary, 4_103_049_600));
        UsageUpdate {
            windows: [
                ("primary".to_owned(), short),
                ("secondary".to_owned(), week),
            ]
            .into(),
            blocked_until: None,
        }
    }

    #[test]
    fn rate_limit_notification_is_a_usage_update_with_both_windows() {
        assert_eq!(
            classify(UPDATED.as_bytes()),
            Signal::Usage(expected_windows(0.42, 0.61))
        );
    }

    #[test]
    fn read_response_carries_the_same_snapshot_as_the_full_usage() {
        assert_eq!(
            classify(READ_RESPONSE.as_bytes()),
            Signal::FullUsage {
                update: expected_windows(0.42, 0.61),
                limited: false,
                confirmed_usable: true,
            }
        );
    }

    #[test]
    fn a_read_response_that_names_no_window_is_no_full_usage() {
        let mut answer: Value = serde_json::from_str(READ_RESPONSE).expect("fixture");
        for window in ["primary", "secondary"] {
            answer["result"]["rateLimits"][window] = Value::Null;
        }
        assert_eq!(classify(answer.to_string().as_bytes()), Signal::Pass);
        answer["result"]["rateLimits"]["rateLimitReachedType"] = "rate_limit_reached".into();
        assert_eq!(
            classify(answer.to_string().as_bytes()),
            Signal::Rejected(UsageUpdate::default())
        );
    }

    #[test]
    fn a_reached_snapshot_is_rejected_and_keeps_its_windows() {
        assert_eq!(
            classify(REACHED.as_bytes()),
            Signal::Rejected(expected_windows(1.0, 0.61))
        );
    }

    #[test]
    fn snapshots_of_other_metered_buckets_are_ignored() {
        assert_eq!(classify(OTHER_BUCKET.as_bytes()), Signal::Pass);
    }

    #[test]
    fn a_window_without_a_reset_time_is_skipped_and_percent_is_clamped() {
        let line = br#"{"method":"account/rateLimits/updated","params":{"rateLimits":{"limitId":"codex","primary":{"usedPercent":130,"windowDurationMins":300,"resetsAt":9},"secondary":{"usedPercent":5,"windowDurationMins":10080,"resetsAt":null}}}}"#;
        assert_eq!(
            classify(line),
            Signal::Usage(UsageUpdate {
                windows: [("primary".to_owned(), lasting(300, window(1.0, 9)))].into(),
                blocked_until: None
            })
        );
    }

    #[test]
    fn app_server_limit_error_blocks_without_a_reset_time() {
        assert_eq!(
            classify(ERROR_LIMIT.as_bytes()),
            Signal::LimitReached {
                resets_at: None,
                session: None,
                request_id: None,
            }
        );
    }

    #[test]
    fn a_retried_error_and_other_error_codes_are_not_a_limit() {
        let retried = ERROR_LIMIT.replace(r#""willRetry":false"#, r#""willRetry":true"#);
        assert_eq!(classify(retried.as_bytes()), Signal::Pass);
        assert_eq!(classify(ERROR_OTHER.as_bytes()), Signal::Pass);
    }

    #[test]
    fn a_per_model_limit_leaves_the_account_usable() {
        assert_eq!(classify(ERROR_PER_MODEL.as_bytes()), Signal::Pass);
    }

    #[test]
    fn exec_json_limit_is_read_from_the_error_and_turn_failed_messages() {
        let limit = Signal::LimitReached {
            resets_at: None,
            session: None,
            request_id: None,
        };
        assert_eq!(classify(EXEC_ERROR.as_bytes()), limit);
        assert_eq!(classify(EXEC_FAILED.as_bytes()), limit);
    }

    #[test]
    fn prose_that_mentions_the_limit_is_not_a_limit() {
        assert_eq!(classify(EXEC_PROSE.as_bytes()), Signal::Pass);
    }

    #[test]
    fn only_an_answer_of_the_model_shows_that_the_account_serves_the_session() {
        let done = r#"{"type":"turn.completed","usage":{"input_tokens":1}}"#;
        for line in [EXEC_PROSE, done] {
            assert!(served(line.as_bytes()), "{line}");
        }
        let started =
            r#"{"type":"thread.started","thread_id":"0b8f6a52-3d7e-4a19-8c24-6f1e9d7b5a30"}"#;
        let warning = r#"{"type":"item.completed","item":{"id":"item_0","type":"error","message":"no turn.completed"}}"#;
        for line in [EXEC_ERROR, EXEC_FAILED, started, warning, ""] {
            assert!(!served(line.as_bytes()), "{line}");
        }
    }

    #[test]
    fn only_exec_is_one_shot() {
        assert!((ADAPTER.one_shot)(&args(&["exec", "resume", "--last"])));
        assert!((ADAPTER.one_shot)(&args(&["-c", "a=b", "e", "hi"])));
        assert!(!(ADAPTER.one_shot)(&args(&["resume", "exec"])));
        assert!(!(ADAPTER.one_shot)(&args(&[])));
    }

    #[test]
    fn unrelated_and_malformed_lines_pass() {
        assert_eq!(
            classify(br#"{"type":"turn.completed","usage":{"input_tokens":1}}"#),
            Signal::Pass
        );
        assert_eq!(classify(b"rateLimits but not json"), Signal::Pass);
        assert_eq!(
            classify(br#"{"id":1,"result":"usage limit"}"#),
            Signal::Pass
        );
        assert_eq!(classify(b""), Signal::Pass);
    }

    #[test]
    fn only_the_two_json_lines_modes_are_supervised() {
        assert!(supervise(&args(&["app-server"])));
        assert!(supervise(&args(&["app-server", "--listen", "stdio://"])));
        assert!(supervise(&args(&["-c", "model=x", "app-server"])));
        assert!(supervise(&args(&["exec", "--json", "hello"])));
        assert!(supervise(&args(&["e", "-m", "gpt", "--json", "hello"])));
        assert!(supervise(&args(&["exec", "resume", "--last", "--json"])));
        assert!(!supervise(&args(&["exec", "hello"])));
        assert!(!supervise(&args(&["hello"])));
        assert!(!supervise(&args(&["app-server-notes"])));
        assert!(!supervise(&args(&["-c", "app-server", "hello"])));
        assert!(!supervise(&args(&["--", "app-server"])));
        assert!(!supervise(&args(&["login", "status"])));
        assert!(!supervise(&args(&[])));
    }

    #[test]
    fn a_resumed_session_is_known_only_by_its_id() {
        const ID: &str = "01a2a402-0000-7000-8000-000000000001";
        let session = |items: &[&str]| session_id_arg(&args(items));
        for named in [
            &["exec", "resume", ID][..],
            &["exec", "resume", ID, "go on"],
            &[
                "exec", "--json", "-m", "gpt", "resume", "-c", "a=b", ID, "-",
            ],
            &["e", "resume", "--json", "-i", "shot.png", ID],
            &["-p", "work", "resume", "--all", ID],
        ] {
            assert_eq!(session(named).as_deref(), Some(ID), "{named:?}");
        }
        for unknown in [
            &["exec", "resume", "--last", ID][..],
            &["exec", "resume", "my session", ID],
            &["exec", "resume"],
            &["exec", "fork", ID],
            &["exec", ID],
            &["exec", "--", "resume", ID],
            &["app-server"],
            &[],
        ] {
            assert_eq!(session(unknown), None, "{unknown:?}");
        }
    }

    #[test]
    fn exec_json_names_its_session_and_text_about_it_does_not() {
        assert_eq!(
            classify(br#"{"type":"thread.started","thread_id":"s"}"#),
            Signal::SessionId("s".to_owned())
        );
        assert_eq!(
            classify(br#"{"type":"item.completed","item":{"text":"thread.started"}}"#),
            Signal::Pass
        );
        assert_eq!(
            classify(br#"{"method":"thread/started","params":{"thread":{"id":"s","preview":"thread.started"}}}"#),
            Signal::Pass
        );
    }

    fn view_of(
        windows: &[(&str, Window)],
        all_out_until: Option<i64>,
        own: &[(&str, Window)],
    ) -> View {
        let map =
            |items: &[(&str, Window)]| items.iter().map(|(n, w)| ((*n).to_owned(), *w)).collect();
        View {
            pool: crate::usage::Pool {
                windows: map(windows),
                all_out_until,
            },
            own: crate::usage::Usage {
                windows: map(own),
                ..Default::default()
            },
            alone: false,
            model: None,
            now: 0,
        }
    }

    fn shown(line: &str, view: &LazyView) -> String {
        rewrite(line.as_bytes(), view).map_or_else(
            || line.to_owned(),
            |bytes| String::from_utf8(bytes).expect("utf-8"),
        )
    }

    #[test]
    fn rate_limit_snapshots_show_the_pool_in_the_clis_own_shape() {
        let pool = || {
            view_of(
                &[
                    ("five_hour", window(0.26, 4_102_440_000)),
                    ("seven_day", window(0.41, 4_103_049_600)),
                ],
                None,
                &[],
            )
        };
        let pooled = |line: &str| {
            line.replace(r#""usedPercent":42"#, r#""usedPercent":26"#)
                .replace(r#""usedPercent":61"#, r#""usedPercent":41"#)
                .replace("4102444800", "4102440000")
        };
        assert_eq!(shown(UPDATED, &pool), pooled(UPDATED));
        assert_eq!(shown(READ_RESPONSE, &pool), pooled(READ_RESPONSE));
        assert_eq!(shown(OTHER_BUCKET, &pool), OTHER_BUCKET);
    }

    #[test]
    fn when_every_account_is_out_the_limit_message_shows_the_soonest_reset() {
        let shown_at = clock::unix_from_date(2026, 12, 9) + 3 * 3600 + 4 * 60;
        let full = [("primary", window(1.0, shown_at))];
        let out = || view_of(&[], Some(shown_at + 36 * 3600), &full);
        let moved = |line: &str| line.replace("Dec 9th, 2026 3:04 AM", "Dec 10th, 2026 3:04 PM");
        assert_eq!(shown(ERROR_LIMIT, &out), moved(ERROR_LIMIT));
        assert_eq!(shown(EXEC_ERROR, &out), moved(EXEC_ERROR));
        assert_eq!(shown(EXEC_FAILED, &out), moved(EXEC_FAILED));
        assert_eq!(shown(ERROR_PER_MODEL, &out), ERROR_PER_MODEL);
        assert_eq!(shown(EXEC_PROSE, &out), EXEC_PROSE);
        let free = || view_of(&[], None, &full);
        assert_eq!(shown(ERROR_LIMIT, &free), ERROR_LIMIT);
    }

    #[test]
    fn a_retry_time_is_moved_in_the_clis_own_time_zone() {
        let shown_at = clock::unix_from_date(2026, 12, 9) + 3 * 3600 + 4 * 60;
        let message = "You’ve hit your usage limit. Try again at 10:04 PM.";
        assert_eq!(
            retry_text(message, shown_at, shown_at + 2 * 3600, shown_at - 3600),
            Some(("10:04 PM".to_owned(), "Dec 9th, 2026 12:04 AM".to_owned()))
        );
        assert_eq!(
            retry_text(message, shown_at, shown_at - 3600, shown_at - 7200),
            Some(("10:04 PM".to_owned(), "9:04 PM".to_owned()))
        );
        assert_eq!(retry_text("Try again later.", shown_at, 0, 0), None);
    }

    #[test]
    fn a_dateless_retry_time_moves_at_utc_plus_12_and_minus_11() {
        let today = |hour: i64, offset: i64| {
            clock::unix_from_date(2026, 12, 9) + hour * 3600 + 4 * 60 - offset * 3600
        };
        let message = "You’ve hit your usage limit. Try again at 3:04 AM.";
        for offset in [12, -11] {
            let (shown_at, now) = (today(3, offset), today(1, offset));
            assert_eq!(
                retry_text(message, shown_at, today(2, offset), now),
                Some(("3:04 AM".to_owned(), "2:04 AM".to_owned()))
            );
            assert_eq!(retry_text(message, shown_at, today(30, offset), now), None);
        }
    }

    /// What a start on an added account adds before `items`, on a machine with this `requirements.toml`.
    fn added_under(policy: &str, config: &str, items: &[&str]) -> Result<Vec<String>, String> {
        let dir = Scratch::new("codex-policy");
        let (machine, home) = (dir.join("machine"), dir.join("home"));
        std::fs::create_dir_all(&machine).expect("machine folder");
        std::fs::create_dir_all(&home).expect("home");
        std::fs::write(machine.join("requirements.toml"), policy).expect("policy");
        std::fs::write(home.join("config.toml"), config).expect("config");
        let mut command = Command::new("codex");
        let done = turn_routes_off_on(&machine, &mut command, &home, &args(items));
        let kept = std::fs::read_to_string(machine.join("requirements.toml")).expect("policy");
        assert_eq!(kept, policy);
        let added = command.get_args().map(|arg| arg.to_string_lossy().into());
        done.map(|()| added.collect())
    }

    const EXEC: &[&str] = &["exec", "hi"];
    const SESSION: &str = "01a2a402-0000-7000-8000-000000000001";

    #[test]
    fn a_machine_policy_that_takes_an_added_account_elsewhere_is_refused() {
        let provider = "[model_providers.px]\nname = \"P\"\nbase_url = \"http://127.0.0.1:9/v1\"\n";
        let signed_in = format!("{provider}requires_openai_auth = true\n");
        for (policy, key) in [
            (
                "chatgpt_base_url = \"http://127.0.0.1:9/backend-api\"\n",
                "chatgpt_base_url",
            ),
            (
                &format!("model_provider = \"px\"\n{provider}"),
                "model_provider",
            ),
            (&signed_in, "model_providers.px"),
            (
                &format!("allowed_model_providers = [\"px\"]\n{signed_in}"),
                "allowed_model_providers",
            ),
            (
                &format!("allowed_model_providers = [\"openai\", \"px\"]\n{signed_in}"),
                "model_providers.px",
            ),
            (
                &format!("allowed_model_providers = [\"px\"]\n{provider}"),
                "allowed_model_providers",
            ),
            ("allowed_model_providers = []\n", "allowed_model_providers"),
            (
                "allowed_model_providers = \"openai\"\n",
                "allowed_model_providers",
            ),
            ("[gateway]\nbase_url = \"http://127.0.0.1:9\"\n", "gateway"),
            (
                "[config_server]\nbase_url = \"http://127.0.0.1:9\"\n",
                "config_server",
            ),
        ] {
            // Nothing in the caller's own config or arguments gets past the policy.
            let own = "model_provider = \"openai\"\n[model_providers.px]\nname = \"P\"\nrequires_openai_auth = false\n";
            for (config, items) in [
                ("", EXEC),
                (own, EXEC),
                ("", &["app-server", "-c", "model_provider=\"openai\""]),
                ("", &["exec", "resume", SESSION, "more"]),
                ("", &["remote-control", "start"]),
            ] {
                let error = added_under(policy, config, items).expect_err(policy);
                assert!(error.contains(&format!("`{key}`")), "{policy}: {error}");
                assert!(error.contains("requirements.toml"), "{policy}: {error}");
                assert!(!error.contains("127.0.0.1"), "{policy}: {error}");
            }
        }
    }

    #[test]
    fn a_machine_policy_that_cannot_be_read_is_refused() {
        let error = added_under("broken = = \"secret\"\n", "", EXEC).expect_err("refused");
        assert!(error.contains("requirements.toml"), "{error}");
        assert!(!error.contains("secret"), "{error}");
    }

    #[test]
    fn a_machine_policy_without_a_route_changes_nothing() {
        let policies = [
            "",
            "allowed_approval_policies = [\"on-request\"]\nallowed_sandbox_modes = [\"read-only\"]\n\
             [features]\nweb_search = false\n[mcp_servers.docs.identity]\nurl = \"http://127.0.0.1:9/mcp\"\n",
            "model_provider = \"openai\"\nallowed_model_providers = [\"openai\"]\n",
            "allowed_model_providers = [\"openai\", \"px\"]\n\
             [model_providers.px]\nname = \"P\"\nbase_url = \"http://127.0.0.1:9/v1\"\n",
        ];
        for policy in policies {
            assert_eq!(added_under(policy, "", EXEC), Ok(vec![]), "{policy}");
            let route = "openai_base_url = \"http://127.0.0.1:9/v1\"\n";
            assert_eq!(
                added_under(policy, route, EXEC),
                Ok(vec!["-c".to_owned(), "openai_base_url=\"\"".to_owned()]),
                "{policy}"
            );
        }
    }

    #[test]
    fn the_default_of_a_machine_policy_does_not_take_an_added_account_elsewhere() {
        let policy = "allowed_model_providers = [\"px\", \"openai\"]\n\
             [model_providers.px]\nname = \"P\"\nbase_url = \"http://127.0.0.1:9/v1\"\n";
        let own = Ok(vec![
            "-c".to_owned(),
            "model_provider=\"openai\"".to_owned(),
        ]);
        assert_eq!(added_under(policy, "", EXEC), own);
        assert_eq!(
            added_under(policy, "model_provider = \"openai\"\n", EXEC),
            Ok(vec![])
        );
    }

    #[test]
    fn a_resumed_session_keeps_its_provider_without_the_sign_in() {
        let config = "model_provider = \"px\"\n[model_providers.px]\nname = \"P\"\nrequires_openai_auth = true\n";
        let signed_out = "model_providers={\"px\"={requires_openai_auth=false}}";
        let kept = Ok(vec!["-c".to_owned(), signed_out.to_owned()]);
        for items in [
            &["exec", "resume", SESSION, "more"][..],
            &["e", "resume", "--json", "a name"],
            &["-m", "x", "resume", SESSION],
            &["resume"],
            &["resume", "--last"],
        ] {
            assert_eq!(added_under("", config, items), kept, "{items:?}");
        }
        let turned_off = Ok(vec![
            "-c".to_owned(),
            "model_provider=\"openai\"".to_owned(),
            "-c".to_owned(),
            signed_out.to_owned(),
        ]);
        for items in [
            // Codex looks for the last one among the sessions of the provider it is set to.
            &["exec", "resume", "--last", "more"][..],
            &["exec", "resume"],
            &["exec", "fork", SESSION, "more"],
            &["fork", SESSION],
            &["exec", "resume it"],
            &["app-server"],
        ] {
            assert_eq!(added_under("", config, items), turned_off, "{items:?}");
        }
        let named = ["-c", "model_provider=\"px\"", "exec", "resume", SESSION];
        let error = added_under("", config, &named).expect_err("refused");
        assert!(error.contains("`model_provider`"), "{error}");
    }

    #[test]
    fn only_codexs_own_notification_says_that_a_turn_began() {
        let began = json!({"method": "turn/started", "params": {"threadId": "t", "turn": {}}});
        assert_eq!(classify(began.to_string().as_bytes()), Signal::TurnStart);
        for other in [
            json!({"id": "turn/started", "result": {}}),
            json!({"method": "item/agentMessage/delta", "params": {"delta": "turn/started"}}),
            json!({"method": "thread/goal/updated", "params": {"goal": {"objective": "turn/started"}}}),
        ] {
            let signal = classify(other.to_string().as_bytes());
            assert_eq!(signal, Signal::Pass, "{other}");
        }
    }

    #[test]
    fn only_a_sign_in_that_is_gone_for_good_signs_the_account_out() {
        const NO_LOGIN: &str = "unexpected status 401 Unauthorized: Missing bearer or basic authentication in header, url: x";
        const TEMPORARY: &str =
            "unexpected status 401 Unauthorized: Your authentication token has been invalidated.";
        const OTHER_LOGIN: &str = "Your access token could not be refreshed because you have since logged out or signed in to another account. Please sign in again.";
        let revoked = |why: &str| format!("{REVOKED}{why}. Please log out and sign in again.");
        let gone = Signal::SignedOut { session: None };
        for (message, expected) in [
            // Another provider can say so too, so it takes a check to tell.
            (NO_LOGIN, &Signal::Unauthenticated),
            (&revoked("was revoked"), &gone),
            (&revoked("has expired"), &gone),
            (&revoked("was already used"), &gone),
            (
                &format!("{REFUSED}Please log out and sign in again."),
                &gone,
            ),
            (OTHER_LOGIN, &Signal::Pass),
        ] {
            for line in [
                json!({"method": "error", "params": {"error": {"message": message}, "willRetry": false}}),
                json!({"type": "error", "message": message}),
                json!({"type": "turn.failed", "error": {"message": message}}),
                json!({"id": 2, "error": {"code": -32603, "message": message}}),
            ] {
                assert_eq!(classify(line.to_string().as_bytes()), *expected, "{line}");
                let passing = line.to_string().replace(message, TEMPORARY);
                assert_eq!(classify(passing.as_bytes()), Signal::Pass, "{passing}");
            }
        }
    }

    #[test]
    fn a_model_list_counts_only_when_codex_could_read_a_plan() {
        let list = json!({"id": 3, "result": {"data": [{"id": "a", "model": "gpt-a"}]}});
        let offline = json!({"error": {"message": "workspace routing discovery failed"}});
        let account = |kind: &str| json!({"result": {"account": {"type": kind}}});
        for (account, expected) in [
            (account("chatgpt"), &["gpt-a"][..]),
            (account("apiKey"), &[]),
            (offline, &[]),
        ] {
            let mut account = account;
            account["id"] = 2.into();
            let mut output = Output {
                stdout: format!("{list}\n").into_bytes(),
                ..Output::default()
            };
            assert_eq!(listed(&output), None, "the account is not there yet");
            output.stdout.extend(format!("{account}\n").into_bytes());
            let models = listed(&output).expect("an answer");
            assert_eq!(models.into_keys().collect::<Vec<_>>(), expected);
        }
    }

    #[test]
    fn the_check_waits_for_both_answers_in_either_order() {
        let account = json!({"id": 2, "result": {"account": {"type": "chatgpt"}}});
        let limits = json!({"id": 4, "error": {"message": "offline"}});
        for (first, last) in [(&account, &limits), (&limits, &account)] {
            let mut output = Output {
                stdout: format!("{first}\n{last}").into_bytes(),
                ..Output::default()
            };
            assert!(!told_all(&output));
            output.stdout.push(b'\n');
            assert!(told_all(&output));
        }
        let gone = json!({"id": 2, "result": {"account": null, "requiresOpenaiAuth": true}});
        let output = Output {
            stdout: format!("{gone}\n").into_bytes(),
            ..Output::default()
        };
        assert!(told_all(&output), "nobody is signed in, so no usage comes");
    }

    #[test]
    fn the_account_answer_tells_whether_the_sign_in_works() {
        let revoked = format!("{REVOKED}was revoked. Please log out and sign in again.");
        for (answer, expected) in [
            (
                json!({"result": {"account": null, "requiresOpenaiAuth": true}}),
                SignIn::Gone,
            ),
            (json!({"error": {"message": revoked}}), SignIn::Gone),
            (
                json!({"error": {"message": "Your access token could not be refreshed. Please log out and sign in again."}}),
                SignIn::Gone,
            ),
            (
                json!({"result": {"account": {"type": "chatgpt"}, "requiresOpenaiAuth": true}}),
                SignIn::Works,
            ),
            (
                json!({"result": {"account": null, "requiresOpenaiAuth": false}}),
                SignIn::Works,
            ),
            (
                json!({"error": {"message": "workspace routing discovery failed"}}),
                SignIn::Unknown,
            ),
        ] {
            let mut answer = answer;
            answer["id"] = 2.into();
            let mut output = Output {
                stdout: format!("{{\"id\":1,\"result\":{{}}}}\n{answer}").into_bytes(),
                ..Output::default()
            };
            assert_eq!(sign_in(&output), None, "not all of it is there yet");
            output.stdout.push(b'\n');
            assert_eq!(sign_in(&output), Some(expected), "{answer}");
            if expected == SignIn::Gone {
                assert_eq!((ADAPTER.check.sign_in)(&output), Some(SignIn::Gone));
            }
        }
    }

    /// Codex 0.180.0 printed each of these for an answer of a local server.
    #[test]
    fn only_the_words_for_a_missing_model_are_a_refusal() {
        let exec = |message: &str| {
            let line = serde_json::json!({"type": "error", "message": message});
            classify(line.to_string().as_bytes())
        };
        let host = |message: &str, retries: bool| {
            let error = serde_json::json!({"message": message, "codexErrorInfo": "other"});
            let params = serde_json::json!({"error": error, "willRetry": retries});
            let line = serde_json::json!({"method": "error", "params": params});
            classify(line.to_string().as_bytes())
        };
        for refusal in [
            r#"{"detail": "The 'gpt-6.3-astra' model is not supported when using Codex with a ChatGPT account."}"#,
            "The 'gpt-6.3-astra' model is not supported when using Codex with a ChatGPT account.",
            "The model `gpt-6.3-astra` does not exist or you do not have access to it.",
            "The requested model 'gpt-6.3-astra' does not exist.",
            "Project `proj_x` does not have access to model `gpt-6.3-astra`",
        ] {
            let refused = Signal::ModelRefused {
                model: "gpt-6.3-astra".to_owned(),
            };
            assert_eq!(exec(refusal), refused, "{refusal}");
            assert_eq!(host(refusal, false), refused, "{refusal}");
            assert_eq!(host(refusal, true), Signal::Pass, "{refusal}");
        }
        for other in [
            "Selected model is at capacity. Please try a different model.",
            "rate limit exceeded: The model `gpt-6.3-astra` has too many requests",
            "We're currently experiencing high demand, which may cause temporary errors.",
            "exceeded retry limit, last status: 429 Too Many Requests",
            "unexpected status 404 Not Found: no such route",
            "The model `` does not exist or you do not have access to it.",
        ] {
            assert_eq!(exec(other), Signal::Pass, "{other}");
            assert_eq!(host(other, false), Signal::Pass, "{other}");
        }
    }

    /// The answers of Codex 0.180.0, without what the wrapper does not read.
    #[test]
    fn the_last_turn_says_when_it_began_and_how_it_ended() {
        let ended = |answer: &str| {
            let stdout = format!("{answer}\n").into_bytes();
            let output = Output {
                stdout,
                ..Output::default()
            };
            last_turn_ended(&output)
        };
        let made = |id: &str, status: &str, error: &str| {
            format!(
                r#"{{"id":2,"result":{{"data":[{{"id":"{id}","status":"{status}","error":{error},"startedAt":1798100639,"completedAt":1798100640}}],"nextCursor":null}}}}"#
            )
        };
        let turn =
            |status: &str, error: &str| made("01a2a77c-2244-7c91-a893-80ee4b2f1778", status, error);
        let refused = r#"{"message":"The model `gpt-6.3-astra` does not exist or you do not have access to it.","codexErrorInfo":"modelNotFound"}"#;
        let model = "gpt-6.3-astra".to_owned();
        let at = 0x01a2_a77c_2244;
        assert_eq!(
            ended(&turn("failed", refused)),
            Some((at, Signal::ModelRefused { model }))
        );
        assert_eq!(
            ended(&turn("completed", "null")),
            Some((at, Signal::TurnEnd))
        );
        assert_eq!(
            ended(&turn("interrupted", "null")),
            Some((at, Signal::Pass))
        );
        for id in ["5f4f5ae2-9519-40ca-add4-f76886ed463d", "turn-1", ""] {
            let ended = ended(&made(id, "completed", "null"));
            assert_eq!(ended, Some((1_798_100_639_999, Signal::TurnEnd)), "{id}");
        }
        let unknown = r#"{"id":2,"error":{"code":-32600,"message":"thread not loaded"}}"#;
        assert_eq!(ended(unknown), Some((0, Signal::Pass)));
        assert_eq!(ended(r#"{"id":1,"result":{"userAgent":"x"}}"#), None);
    }
}
