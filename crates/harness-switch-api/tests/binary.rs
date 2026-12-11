//! The real `harness-switch-api` process, from the outside.

mod support;

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::net::SocketAddr;
use std::process::{Child, Command, Stdio};

use harness_switch_api::entries::auth_index;
use support::{KEY, World, authed, call};

const BIN: &str = env!("CARGO_BIN_EXE_harness-switch-api");

impl World {
    /// Adds the `[api]` table the binary reads, with the key in a file of ours.
    fn api_table(&self) {
        let key_file = self.root.join("management-key");
        fs::write(&key_file, format!("{KEY}\n")).expect("write key file");
        let mut config = OpenOptions::new()
            .append(true)
            .open(&self.paths.config_file)
            .expect("open config");
        write!(
            config,
            "[api]\nmanagement_key_file = '{}'\nui_path = '{}'\n",
            key_file.display(),
            self.ui_file.display()
        )
        .expect("append api table");
    }

    fn command(&self) -> Command {
        let mut command = Command::new(BIN);
        command
            .env("HARNESS_SWITCH_CONFIG", &self.paths.config_file)
            .env("HARNESS_SWITCH_DATA_DIR", &self.paths.data_dir)
            .env("HARNESS_SWITCH_STATE_DIR", &self.paths.state_dir)
            .env("HOME", self.root.join("home"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        command
    }
}

/// Waits for the "listening on" line and returns the bound address.
fn listening(child: &mut Child) -> SocketAddr {
    let stderr = child.stderr.take().expect("piped stderr");
    let mut seen = String::new();
    for line in BufReader::new(stderr).lines() {
        let line = line.expect("stderr line");
        if let Some(addr) = line.split("listening on http://").nth(1) {
            return addr.trim().parse().expect("listen address");
        }
        seen.push_str(&line);
        seen.push('\n');
    }
    panic!("the server never reported its address; stderr:\n{seen}");
}

#[test]
fn a_non_loopback_listen_address_is_refused_before_anything_binds() {
    let world = World::new("bin-refuse");
    world.api_table();
    for listen in ["0.0.0.0:0", "[::]:0", "192.0.2.1:0", "localhost:0"] {
        let output = world
            .command()
            .args(["--listen", listen])
            .output()
            .expect("run");
        assert_eq!(output.status.code(), Some(2), "{listen}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("listen address"),
            "{listen}: unexpected stderr {stderr}"
        );
    }
}

#[test]
fn the_binary_serves_the_accounts_from_its_config_on_loopback() {
    let world = World::new("bin-serve");
    world.api_table();
    let mut child = world
        .command()
        .args(["--listen", "127.0.0.1:0"])
        .spawn()
        .expect("start");
    let addr = listening(&mut child);
    assert!(addr.ip().is_loopback());
    let body = authed(addr, "GET", "/v8/management/credentials").json();
    let names: Vec<_> = body["files"]
        .as_array()
        .expect("files")
        .iter()
        .map(|entry| entry["name"].as_str().expect("name"))
        .collect();
    assert_eq!(
        names,
        ["claude-alice@example.com", "claude-bob@example.com"]
    );
    assert_eq!(call(addr, "GET", "/management.html", &[], "").status, 200);
    let id = authed(addr, "GET", "/v8/management/server/server-id").json();
    assert_eq!(
        fs::read_to_string(world.paths.state_dir.join("api-server-id")).expect("persisted id"),
        id["server-id"].as_str().expect("id")
    );
    child.kill().expect("stop server");
    child.wait().expect("reap server");
}

#[cfg(target_os = "linux")]
mod strace {
    use super::*;
    use std::path::Path;
    use std::time::{Duration, Instant};

    const STRACE: &str = "/usr/bin/strace";

    fn strace_works() -> bool {
        let works = Command::new(STRACE)
            .args(["-qq", "-o", "/dev/null", "-e", "trace=%network", "true"])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !works {
            assert!(
                std::env::var_os("CI").is_none(),
                "CI must run the strace tests: install strace on the Linux runner"
            );
            eprintln!("skipped: strace is missing or may not trace here");
        }
        works
    }

    fn first_pid(trace: &Path) -> String {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let text = fs::read_to_string(trace).unwrap_or_default();
            if let Some(pid) = text.split_whitespace().next() {
                return pid.to_owned();
            }
            assert!(Instant::now() < deadline, "strace wrote nothing");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The server is traced from its first instruction while it answers one request of every kind.
    #[test]
    fn serving_every_kind_of_route_makes_no_outbound_connection_and_touches_no_home() {
        if !strace_works() {
            return;
        }
        let world = World::new("bin-strace");
        world.api_table();
        let trace = world.root.join("api.trace");
        let mut strace = Command::new(STRACE);
        strace
            .args([
                "-f",
                "-qq",
                "-e",
                "trace=%network,%file",
                "-e",
                "signal=none",
                "-o",
            ])
            .arg(&trace)
            .arg(BIN)
            .args(["--listen", "127.0.0.1:0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        for (name, value) in [
            ("HARNESS_SWITCH_CONFIG", &world.paths.config_file),
            ("HARNESS_SWITCH_DATA_DIR", &world.paths.data_dir),
            ("HARNESS_SWITCH_STATE_DIR", &world.paths.state_dir),
        ] {
            strace.env(name, value);
        }
        let mut child = strace.spawn().expect("start under strace");
        let addr = listening(&mut child);
        let pid = first_pid(&trace);

        let api_call_body = format!(
            r#"{{"auth_index":"{}","method":"GET","url":"https://example.invalid/usage","header":{{"Authorization":"Bearer $TOKEN$"}}}}"#,
            auth_index("claude", "alice@example.com")
        );
        let key = format!("Bearer {KEY}");
        let headers = [("Authorization", key.as_str())];
        for (method, target, body) in [
            ("GET", "/v0/management/auth-files", ""),
            ("GET", "/v8/management/credentials?page=1&page_size=1", ""),
            ("GET", "/v8/management/config", ""),
            ("GET", "/v8/management/server/latest-version", ""),
            ("GET", "/v0/management/usage-queue", ""),
            ("GET", "/v0/management/plugin-store", ""),
            ("POST", "/v0/management/api-call", api_call_body.as_str()),
            (
                "POST",
                "/v8/management/requests/api-call",
                api_call_body.as_str(),
            ),
            ("POST", "/v0/management/quota/fetch", ""),
            ("GET", "/v0/management/auth-files/download?name=x", ""),
            ("PATCH", "/v0/management/auth-files/status", "{}"),
            ("POST", "/v1/messages", "{}"),
            ("GET", "/management.html", ""),
            ("GET", "/healthz", ""),
        ] {
            let reply = call(addr, method, target, &headers, body);
            assert!(reply.status != 0, "{method} {target}");
        }

        let terminated = Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .expect("run kill");
        assert!(terminated.success(), "could not stop the traced server");
        let deadline = Instant::now() + Duration::from_secs(10);
        while child.try_wait().expect("poll strace").is_none() {
            if Instant::now() > deadline {
                let _ = child.kill();
                panic!("strace did not exit after the server was stopped");
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        let calls = fs::read_to_string(&trace).expect("trace file");
        assert!(
            calls.contains("accept"),
            "the trace should show requests being served"
        );
        assert!(
            !calls.contains("connect("),
            "outbound connect():\n{}",
            calls
                .lines()
                .filter(|l| l.contains("connect("))
                .collect::<Vec<_>>()
                .join("\n")
        );
        for bind in calls.lines().filter(|line| line.contains("bind(")) {
            assert!(
                bind.contains("127.0.0.1"),
                "bound a non-loopback address: {bind}"
            );
        }
        for account in ["alice@example.com", "bob@example.com"] {
            let home = world.root.join("homes").join(account).display().to_string();
            // Config resolves the folder's own path (the same-folder check), which reads nothing inside it.
            let resolves_the_folder = |l: &str| l.contains(&format!("readlink(\"{home}\","));
            let touched: Vec<_> = calls
                .lines()
                .filter(|l| l.contains(&home) && !resolves_the_folder(l))
                .collect();
            assert!(
                touched.is_empty(),
                "{account}'s home was touched:\n{touched:#?}"
            );
        }
        assert!(
            calls.contains("alice@example.com.json"),
            "the trace should cover the usage state file"
        );
    }
}
