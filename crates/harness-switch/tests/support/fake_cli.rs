//! Stand-in for a vendor CLI, driven by the e2e tests. It never reads anything inside its home directory.
//!
//! It names itself after the last component of `CLAUDE_CONFIG_DIR` and keeps notes in `$FAKE_DIR`:
//! `<name>.args` (its arguments, one per line), `<name>.stdin` (every stdin line) and `login.txt`.
//! `$FAKE_DIR/<name>.behavior` picks what a stream-json turn does: `ok` (default), `limited`, `exit3` or `die`.

use std::env;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

const REJECTED: &str = include_str!("../fixtures/rate_limit_rejected.json");
const ASSISTANT_LIMIT: &str = include_str!("../fixtures/assistant_limit.json");
const RESULT_LIMIT: &str = include_str!("../fixtures/result_limit.json");

fn emit(line: &str) {
    let mut out = io::stdout().lock();
    let _ = out.write_all(line.trim_end().as_bytes());
    let _ = out.write_all(b"\n");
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

fn finish_ok(name: &str, session: &str) {
    emit(&format!(
        r#"{{"type":"assistant","message":{{"role":"assistant","content":[{{"type":"text","text":"ok from {name}"}}]}},"session_id":"{session}"}}"#
    ));
    emit(&format!(
        r#"{{"type":"result","subtype":"success","is_error":false,"result":"ok from {name}","session_id":"{session}"}}"#
    ));
}

fn stream(name: &str, dir: &Path, args: &[String]) -> i32 {
    let session = flag_value(args, "--session-id")
        .or_else(|| flag_value(args, "--resume"))
        .unwrap_or_default();
    let behavior = fs::read_to_string(dir.join(format!("{name}.behavior")))
        .map(|text| text.trim().to_owned())
        .unwrap_or_else(|_| "ok".to_owned());
    for line in io::stdin().lock().lines().map_while(Result::ok) {
        append(&dir.join(format!("{name}.stdin")), &line);
        if line.contains(r#""subtype":"initialize""#) {
            let request_id = serde_json::from_str::<serde_json::Value>(&line)
                .ok()
                .and_then(|value| value["request_id"].as_str().map(str::to_owned))
                .unwrap_or_default();
            emit(&format!(
                r#"{{"type":"control_response","response":{{"subtype":"success","request_id":"{request_id}","response":{{}}}}}}"#
            ));
        } else if line.contains(r#""type":"user""#) {
            emit(&format!(
                r#"{{"type":"system","subtype":"init","session_id":"{session}","model":"fake"}}"#
            ));
            match behavior.as_str() {
                "limited" => {
                    emit(REJECTED);
                    emit(ASSISTANT_LIMIT);
                    emit(RESULT_LIMIT);
                }
                "exit3" => {
                    finish_ok(name, &session);
                    return 3;
                }
                "die" => {
                    finish_ok(name, &session);
                    return die();
                }
                _ => finish_ok(name, &session),
            }
        }
    }
    0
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

fn plain(name: &str) -> i32 {
    let mut out = io::stdout().lock();
    let _ = out.write_all(format!("acct={name}\n").as_bytes());
    let _ = out.write_all(b"raw\x00\xff\n");
    let _ = out.flush();
    eprintln!("to-stderr");
    env::var("FAKE_EXIT")
        .ok()
        .and_then(|code| code.parse().ok())
        .unwrap_or(0)
}

fn login(dir: &Path, home: &Path, args: &[String]) -> i32 {
    append(
        &dir.join("login.txt"),
        &format!("home={}\nargs={}", home.display(), args.join(" ")),
    );
    env::var("FAKE_LOGIN_EXIT")
        .ok()
        .and_then(|code| code.parse().ok())
        .unwrap_or(0)
}

fn main() {
    let raw: Vec<OsString> = env::args_os().skip(1).collect();
    let args: Vec<String> = raw
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let home = PathBuf::from(env::var_os("CLAUDE_CONFIG_DIR").unwrap_or_default());
    let name = home
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let dir = PathBuf::from(env::var_os("FAKE_DIR").unwrap_or_default());
    if !dir.as_os_str().is_empty() {
        let _ = fs::write(dir.join(format!("{name}.args")), args.join("\n"));
    }
    let code = if args.first().map(String::as_str) == Some("auth") {
        login(&dir, &home, &args)
    } else if args.iter().any(|arg| arg.contains("stream-json")) {
        stream(&name, &dir, &args)
    } else {
        plain(&name)
    };
    std::process::exit(code);
}
