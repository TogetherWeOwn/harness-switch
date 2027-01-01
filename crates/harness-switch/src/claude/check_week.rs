use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{ChildStdin, Command, Stdio};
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
const WEEK_SECONDS: i64 = 7 * 86400;

pub(crate) fn run(
    setup: &CliSetup,
    state: &Path,
    still_configured: impl Fn() -> bool,
) -> io::Result<()> {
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
        let store = store.asking(&account.id);
        let blocked_at = before.weekly_blocked_at.unwrap_or(before.updated_at);
        let answer = check(&setup.binary, &account.home, &dir, blocked_at);
        fs::remove_dir_all(&dir)?;
        if !still_configured() {
            break;
        }
        if let Some(week) = answer {
            store.record_week(&account.id, started, WeekSource::Check(week, &before))?;
        }
    }
    Ok(())
}

fn check(binary: &Path, home: &Path, dir: &Path, blocked_at: i64) -> Option<OpenWeek> {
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
    let version = exchange(isolated().arg("--version"), |input, reader| {
        drop(input);
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        line.ends_with('\n').then_some(())?;
        claude::version(&line)
    })?;
    if version < claude::SIGN_IN_SINCE {
        return None;
    }
    let mut command = isolated();
    let has_token = !claude::is_default_home(home)
        && claude::use_setup_token(&mut command, home)
            .inspect_err(|error| eprintln!("harness-switch: {error}"))
            .ok()?;
    let mut settings = serde_json::Map::new();
    settings.insert("disableAllHooks".into(), true.into());
    command
        .env(claude::SIGN_IN_ENV, std::path::absolute(home).ok()?)
        .arg("--settings")
        .arg(claude::unrouted(settings, has_token))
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
    let body = exchange(&command, usage_reply)?;
    reading(&body, started, clock::now(), blocked_at)
}

fn usage_reply(mut input: ChildStdin, reader: &mut dyn BufRead) -> Option<Value> {
    input.write_all(REQUEST.as_bytes()).ok()?;
    let mut input = Some(input);
    let mut reply = None;
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line).ok()? == 0 {
            return reply;
        }
        let event: claude::StdoutLine = serde_json::from_slice(line.strip_suffix(b"\n")?).ok()?;
        if !event.error.is_null() || event.api_error.is_some() {
            return None;
        }
        match event.r#type.as_str() {
            "system"
                if matches!(
                    event.subtype.as_deref(),
                    Some("ui_invalidate" | "init" | "status")
                ) && event.response.is_none() => {}
            "control_response" if reply.is_none() => {
                let response = event.response?;
                if response.request_id.as_deref() != Some("week")
                    || response.subtype.as_deref() != Some("success")
                {
                    return None;
                }
                reply = Some(serde_json::from_str(response.response?.get()).ok()?);
                drop(input.take());
            }
            _ => return None,
        }
    }
}

fn exchange<T: Send + 'static>(
    command: &Command,
    read: fn(ChildStdin, &mut dyn BufRead) -> Option<T>,
) -> Option<T> {
    let stdio = proc::StdioConfig {
        stdin: Stdio::piped(),
        stdout: Stdio::piped(),
        stderr: Stdio::null(),
    };
    let mut child = proc::OwnedChild::spawn_isolated(command, stdio).ok()?;
    let input = child.take_stdin()?;
    let output = child.take_stdout()?;
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut reader = BufReader::new(output.take(256 * 1024));
        if let Some(answer) = read(input, &mut reader)
            && reader.fill_buf().is_ok_and(|rest| rest.is_empty())
            && reader.get_ref().limit() > 0
        {
            let _ = tx.send(answer);
        }
    });
    let deadline = Instant::now() + WAIT;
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
    child.terminate();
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

fn reading(body: &Value, started: i64, now: i64, blocked_at: i64) -> Option<OpenWeek> {
    if body["rate_limits_available"] != true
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
    let reset = timestamp(&week["resets_at"])?;
    let breakdown = limits.get("seven_day_breakdown")?;
    let current = if breakdown.is_null() {
        let begin = reset - WEEK_SECONDS;
        begin > blocked_at && (begin..reset).contains(&now)
    } else {
        let as_of = timestamp(&breakdown["as_of"])?;
        let begin = timestamp(&breakdown["window_started_at"])?;
        (started..=now).contains(&as_of)
            && (begin..reset).contains(&as_of)
            && reset - begin == WEEK_SECONDS
    };
    if !current {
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
    OpenWeek::new(percent / 100.0, reset).map(|week| week.observed(started))
}
