//! A throwaway world for the API tests: a config with two accounts, their recorded usage, a UI file,
//! a real loopback server and a minimal HTTP client.

#![allow(dead_code)]

use std::fs;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use harness_switch::paths::{Overrides, Paths};
use harness_switch::store::Store;
use harness_switch::usage::{AccountId, UsageUpdate, Window};
use harness_switch_api::api::Api;
use harness_switch_api::http::Request;
use serde_json::Value;

/// 2026-12-08T00:30:00Z, the instant every golden is fixed at.
pub const NOW: i64 = 1_796_689_800;
pub const KEY: &str = "test-management-key";
pub const SERVER_ID: &str = "20fb88e4-73ab-44db-b5b5-4e7120ba3368";
pub const UI_HTML: &str = "<!doctype html><title>stand-in management page</title>";
pub const HOME_SENTINEL: &str = "HOME-SENTINEL-NOT-A-TOKEN";

static COUNTER: AtomicUsize = AtomicUsize::new(0);

pub struct World {
    pub root: PathBuf,
    pub paths: Paths,
    pub ui_file: PathBuf,
}

impl World {
    /// Accounts `alice@example.com` (usage as in the goldens) and `bob@example.com` (no usage recorded).
    pub fn new(name: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("api-{name}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mut homes = Vec::new();
        for account in ["alice@example.com", "bob@example.com"] {
            let home = root.join("homes").join(account);
            fs::create_dir_all(&home).expect("create home");
            // Anything the API read from inside a home would show up in a response.
            fs::write(home.join("notes.txt"), HOME_SENTINEL).expect("write sentinel");
            homes.push(format!("'{}'", home.display()));
        }
        let config_file = root.join("config.toml");
        fs::write(
            &config_file,
            format!(
                "[claude]\nbinary = '/nonexistent/claude'\nhomes = [{}]\n\n[codex]\ndefault_account = false\n\n[antigravity]\ndefault_account = false\n",
                homes.join(", ")
            ),
        )
        .expect("write config");
        let paths = Paths::resolve(Overrides {
            config_file: Some(config_file),
            data_dir: Some(root.join("data")),
            state_dir: Some(root.join("state")),
        })
        .expect("paths");
        let store = Store::new(&paths.state_dir, "claude");
        let windows = [
            ("five_hour", 0.42, 1_796_693_400),
            ("seven_day", 0.53, 1_797_035_400),
        ]
        .map(|(name, used, resets_at)| (name.to_owned(), Window { used, resets_at }));
        store
            .update(
                &AccountId::new("alice@example.com"),
                UsageUpdate {
                    windows: windows.into(),
                    blocked_until: None,
                },
                NOW - 2,
            )
            .expect("record usage");
        let ui_file = root.join("ui").join("management.html");
        fs::create_dir_all(ui_file.parent().expect("parent")).expect("mkdir");
        fs::write(&ui_file, UI_HTML).expect("write ui");
        Self {
            root,
            paths,
            ui_file,
        }
    }

    pub fn api(&self, key: Option<&str>) -> Api {
        Api {
            paths: self.paths.clone(),
            key: key.map(str::to_owned),
            ui_path: Some(self.ui_file.clone()),
            server_id: SERVER_ID.to_owned(),
            clock: || NOW,
        }
    }

    pub fn record(&self, account: &str, update: UsageUpdate, at: i64) {
        Store::new(&self.paths.state_dir, "claude")
            .update(&AccountId::new(account), update, at)
            .expect("record usage");
    }
}

#[derive(Debug)]
pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|error| panic!("body is not JSON ({error}): {:?}", self.text()))
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// One request over a real TCP connection. `Connection: close` keeps the parsing trivial.
pub fn call(
    addr: SocketAddr,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Reply {
    let mut text =
        format!("{method} {target} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    for (name, value) in headers {
        text.push_str(&format!("{name}: {value}\r\n"));
    }
    text.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    let mut stream = TcpStream::connect(addr).expect("connect to the test server");
    stream.write_all(text.as_bytes()).expect("send request");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read response");
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("response head");
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .expect("status line");
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned()))
        .collect();
    assert!(
        !headers.iter().any(
            |(name, value)| name.eq_ignore_ascii_case("transfer-encoding")
                && value.contains("chunked")
        ),
        "chunked responses are not expected from this server"
    );
    Reply {
        status,
        headers,
        body: raw[split + 4..].to_vec(),
    }
}

pub fn authed(addr: SocketAddr, method: &str, target: &str) -> Reply {
    call(
        addr,
        method,
        target,
        &[("Authorization", &format!("Bearer {KEY}"))],
        "",
    )
}

/// The same request without a socket, from any peer address.
pub fn in_process(
    api: &Api,
    peer: IpAddr,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
) -> Reply {
    let request = Request::new(
        method,
        target,
        headers
            .iter()
            .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
            .collect(),
        Some(peer),
    );
    let response = api.handle(&request);
    Reply {
        status: response.status,
        headers: response.headers,
        body: response.body,
    }
}
