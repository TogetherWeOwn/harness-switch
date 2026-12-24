//! A scheduled Claude Code control request. No host input, shared config, session or pick lock.

use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::config::CliSetup;
use crate::store::{Store, WeekSource};
use crate::usage::OpenWeek;
use crate::{claude, clock, launch, proc};

const REQUEST: &str = concat!(
    r#"{"type":"control_request","request_id":"week","request":{"subtype":"get_usage","skip_behaviors":true}}"#,
    "\n"
);
const WAIT: Duration = Duration::from_secs(10);

pub(crate) fn run(setup: &CliSetup, state: &Path) -> io::Result<()> {
    fs::create_dir_all(state)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(state.join(".claude-week.lock"))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Ok(()),
        Err(fs::TryLockError::Error(e)) => return Err(e),
    }
    let store = Store::new(state, "claude");
    for (index, account) in setup.accounts.iter().enumerate() {
        let started = clock::now();
        let before = store.load(&account.id);
        if account.cordon
            || account.ends_at.is_some_and(|end| end <= started)
            || before.weekly_block(started).is_none()
            || before.updated_at >= started
        {
            continue;
        }
        let dir =
            std::env::temp_dir().join(format!("hs-week-{}-{started}-{index}", std::process::id()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new().mode(0o700).create(&dir)?;
        }
        #[cfg(not(unix))]
        fs::create_dir(&dir)?;
        let answer = check(&setup.binary, &account.home, &dir);
        fs::remove_dir_all(&dir)?;
        if let Some(week) = answer {
            store.record_week(&account.id, started, WeekSource::Check(week, &before))?;
        }
    }
    Ok(())
}

fn check(binary: &Path, home: &Path, dir: &Path) -> Option<OpenWeek> {
    if launch::is_self(binary) {
        return None;
    }
    let binary = std::path::absolute(launch::resolve(binary)?).ok()?;
    let isolated = || {
        let mut command = Command::new(&binary);
        command
            .env_clear()
            .current_dir(dir)
            .env("HOME", dir)
            .env("USERPROFILE", dir)
            .env("CLAUDE_CONFIG_DIR", dir.join("config"))
            .env("DISABLE_AUTOUPDATER", "1");
        for key in ["PATH", "SystemRoot"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        command
    };
    let text = exchange(isolated().arg("--version"), "", WAIT)?;
    if claude::version(std::str::from_utf8(&text).ok()?)? < claude::SIGN_IN_SINCE {
        return None;
    }
    let mut command = isolated();
    let mut settings = serde_json::Map::new();
    settings.insert("disableAllHooks".into(), true.into());
    command
        .env(claude::SIGN_IN_ENV, std::path::absolute(home).ok()?)
        .arg("--settings")
        .arg(claude::unrouted(settings))
        .args([
            "-p",
            "--verbose",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--setting-sources",
            "",
            "--tools",
            "",
            "--strict-mcp-config",
            "--disable-slash-commands",
            "--no-session-persistence",
        ]);
    let started = clock::now();
    let bytes = exchange(&mut command, REQUEST, WAIT)?;
    reading(&serde_json::from_slice(&bytes).ok()?, started, clock::now())
}

/// Keep stdin open until the answer, then require a clean exit and EOF. A partial reply never counts.
fn exchange(command: &mut Command, request: &'static str, wait: Duration) -> Option<Vec<u8>> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut input = child.stdin.take()?;
    let output = child.stdout.take()?;
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut reader = BufReader::new(output.take(256 * 1024));
        let mut line = Vec::new();
        if input.write_all(request.as_bytes()).is_err()
            || reader.read_until(b'\n', &mut line).is_err()
        {
            return;
        }
        drop(input);
        if line.ends_with(b"\n")
            && reader.fill_buf().is_ok_and(|rest| rest.is_empty())
            && reader.get_ref().limit() > 0
        {
            let _ = tx.send(line);
        }
    });
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(exit)) if exit.success() => {
                return rx
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .ok();
            }
            Ok(Some(_)) => return None,
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(_) => break,
        }
    }
    proc::terminate(&mut child);
    None
}

fn timestamp(value: &Value) -> Option<i64> {
    let text = value.as_str()?;
    let utc = text
        .strip_suffix('Z')
        .or_else(|| text.strip_suffix("+00:00"))?;
    let seconds = match utc.split_once('.') {
        Some((seconds, fraction))
            if !fraction.is_empty() && fraction.bytes().all(|b| b.is_ascii_digit()) =>
        {
            seconds
        }
        Some(_) => return None,
        None => utc,
    };
    if seconds.len() != 19 || !seconds.is_ascii() {
        return None;
    }
    let time = clock::parse_rfc3339_utc(text)?;
    (clock::rfc3339(time).strip_suffix('Z')? == seconds).then_some(time)
}

fn open_percent(window: &Value) -> Option<f64> {
    let percent = window["utilization_precise"].as_f64()?;
    (window.get("locked_reason")? == &Value::Null
        && (0.0..100.0).contains(&percent.ceil())
        && percent >= 0.0
        && window["utilization"].as_f64()? == percent.ceil())
    .then_some(percent)
}

fn reading(answer: &Value, started: i64, now: i64) -> Option<OpenWeek> {
    let response = &answer["response"];
    let body = &response["response"];
    if answer["type"] != "control_response"
        || response["subtype"] != "success"
        || response["request_id"] != "week"
        || body["rate_limits_available"] != true
        || body["session"]["total_cost_usd"].as_f64()? != 0.0
        || body["session"]["total_api_duration_ms"] != 0
        || !body["session"]["model_usage"].as_object()?.is_empty()
    {
        return None;
    }
    let limits = &body["rate_limits"];
    if limits["extra_usage"]["is_enabled"] != false || limits["spend"]["enabled"] != false {
        return None;
    }
    let rows = limits["limits"].as_array()?;
    let short = limits.get("five_hour")?;
    if !short.is_null() {
        open_percent(short)?;
    }
    for row in rows.iter().filter(|row| row["kind"] == "session") {
        if short.is_null()
            || row["percent"] != short["utilization"]
            || row["percent_precise"] != short["utilization_precise"]
        {
            return None;
        }
    }

    let week = &limits["seven_day"];
    let breakdown = &limits["seven_day_breakdown"];
    let as_of = timestamp(&breakdown["as_of"])?;
    let reset = timestamp(&week["resets_at"])?;
    let begin = timestamp(&breakdown["window_started_at"])?;
    if !(started..=now).contains(&as_of)
        || !(begin..reset).contains(&as_of)
        || reset - begin != 7 * 86400
    {
        return None;
    }

    let percent = open_percent(week)?;
    let mut rows = rows.iter().filter(|row| row["kind"] == "weekly_all");
    let row = rows.next()?;
    if rows.next().is_some()
        || row["group"] != "weekly"
        || row.get("scope")? != &Value::Null
        || row["percent"] != week["utilization"]
        || row["percent_precise"] != week["utilization_precise"]
        || row["resets_at"] != week["resets_at"]
    {
        return None;
    }
    OpenWeek::new(percent / 100.0, reset)
}
