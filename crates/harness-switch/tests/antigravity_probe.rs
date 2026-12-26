#![cfg(target_os = "linux")]

use std::fs;
use std::io::{Read, Write};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use harness_switch::store::Store;
use harness_switch::usage::{AccountId, UsageUpdate, Window};

const FAR_RESET: i64 = 4_102_444_800;
const TIMEOUT: Duration = Duration::from_secs(10);
static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn wrapper_exe() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_harness-switch"))
}

struct Running(Child);

impl Running {
    fn output(mut self) -> Output {
        fn rest(pipe: Option<impl Read>) -> Vec<u8> {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                pipe.read_to_end(&mut bytes).expect("read pipe");
            }
            bytes
        }
        drop(self.stdin.take());
        let (stdout, stderr) = (self.stdout.take(), self.stderr.take());
        let (stdout, stderr) = thread::scope(|scope| {
            let stderr = scope.spawn(|| rest(stderr));
            (rest(stdout), stderr.join().expect("stderr"))
        });
        let status = self.wait().expect("wait for wrapper");
        Output {
            status,
            stdout,
            stderr,
        }
    }
}

impl Deref for Running {
    type Target = Child;

    fn deref(&self) -> &Child {
        &self.0
    }
}

impl DerefMut for Running {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct ProbeSandbox {
    root: PathBuf,
    home: PathBuf,
    config: PathBuf,
    data: PathBuf,
    state: PathBuf,
    fake: PathBuf,
    bin: PathBuf,
    temp: PathBuf,
}

impl ProbeSandbox {
    fn new(name: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("agy-probe-{name}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let sandbox = Self {
            home: root.join("home"),
            config: root.join("config.toml"),
            data: root.join("data"),
            state: root.join("state"),
            fake: root.join("fake"),
            bin: root.join("bin"),
            temp: root.join("temp"),
            root,
        };
        for dir in [
            sandbox.home.join(".gemini"),
            sandbox.fake.clone(),
            sandbox.bin.clone(),
            sandbox.temp.clone(),
            sandbox.home_of("acctA"),
        ] {
            fs::create_dir_all(dir).expect("create sandbox dir");
        }
        let store = Store::new(&sandbox.state, "antigravity");
        let id = AccountId::new("acctA");
        let now = harness_switch::clock::now();
        store.sign_in(&id, now).expect("seed sign-in");
        store
            .record_models(&id, Default::default(), now)
            .expect("seed models");
        store
            .update(
                &id,
                UsageUpdate {
                    windows: [
                        ("five_hour".to_owned(), Window::new(0.1, FAR_RESET)),
                        ("seven_day".to_owned(), Window::new(0.1, FAR_RESET)),
                    ]
                    .into(),
                    blocked_until: None,
                },
                now,
            )
            .expect("seed usage");
        sandbox
    }

    fn home_of(&self, name: &str) -> PathBuf {
        self.root.join("homes").join(name)
    }

    fn write_config(&self, binary: &Path) {
        let home = self.home_of("acctA");
        fs::write(
            &self.config,
            format!(
                "[antigravity]\nbinary = '{}'\nhomes = ['{}']\n",
                binary.display(),
                home.display()
            ),
        )
        .expect("write config");
    }

    fn agy_path(&self) -> PathBuf {
        self.bin.join("agy")
    }

    fn wrapper(&self) -> Command {
        let mut command = Command::new(wrapper_exe());
        command
            .env("HARNESS_SWITCH_CONFIG", &self.config)
            .env("HARNESS_SWITCH_DATA_DIR", &self.data)
            .env("HARNESS_SWITCH_STATE_DIR", &self.state)
            .env("FAKE_DIR", &self.fake)
            .env("HOME", &self.home)
            .env("PATH", format!("{}:/usr/bin:/bin", self.bin.display()))
            .env("TMPDIR", &self.temp)
            .env_remove("CLOUD_CODE_URL")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_STATE_HOME")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn make_stale(&self) {
        let store = Store::new(&self.state, "antigravity");
        let id = AccountId::new("acctA");
        store
            .update(
                &id,
                UsageUpdate {
                    windows: [
                        ("five_hour".to_owned(), Window::new(0.1, FAR_RESET)),
                        ("seven_day".to_owned(), Window::new(0.1, FAR_RESET)),
                    ]
                    .into(),
                    blocked_until: None,
                },
                1,
            )
            .expect("seed stale usage");
    }

    fn run_print(&self) -> Output {
        let child = Running(
            self.wrapper()
                .args(["antigravity", "-p", "hi"])
                .spawn()
                .expect("spawn wrapper"),
        );
        child.output()
    }

    fn run_print_with_armed_gate(&self) -> (Output, bool) {
        self.arm_gate();
        let mut child = Running(
            self.wrapper()
                .args(["antigravity", "-p", "hi"])
                .spawn()
                .expect("spawn gated wrapper"),
        );
        let mut reprobed = false;
        let started = Instant::now();
        loop {
            if self.gate_asked() {
                reprobed = true;
                self.open_gate();
                break;
            }
            if child.try_wait().expect("poll wrapper").is_some() {
                break;
            }
            assert!(started.elapsed() < TIMEOUT, "gated start hung");
            thread::sleep(Duration::from_millis(10));
        }
        let output = child.output();
        self.disarm_gate();
        (output, reprobed)
    }

    fn arm_gate(&self) {
        let _ = fs::remove_file(self.fake.join("gate.asked"));
        let _ = fs::remove_file(self.fake.join("gate.open"));
        fs::write(self.fake.join("gate.hold"), "").expect("arm gate");
    }

    fn disarm_gate(&self) {
        let _ = fs::remove_file(self.fake.join("gate.hold"));
        let _ = fs::remove_file(self.fake.join("gate.asked"));
        let _ = fs::remove_file(self.fake.join("gate.open"));
    }

    fn open_gate(&self) {
        fs::write(self.fake.join("gate.open"), "").expect("open gate");
    }

    fn gate_asked(&self) -> bool {
        self.fake.join("gate.asked").exists()
    }

    fn probe_count(&self) -> usize {
        fs::read_to_string(self.fake.join("probes.log"))
            .map(|text| text.lines().count())
            .unwrap_or(0)
    }

    fn start_count(&self) -> usize {
        fs::read_to_string(self.fake.join("starts.log"))
            .map(|text| text.lines().count())
            .unwrap_or(0)
    }
}

impl Drop for ProbeSandbox {
    fn drop(&mut self) {
        let _ = fs::write(self.fake.join("gate.open"), "");
        let _ = fs::remove_dir_all(&self.fake);
        let started = Instant::now();
        while self.root.exists() && started.elapsed() < Duration::from_secs(5) {
            if fs::remove_dir_all(&self.root).is_ok() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

fn install_script(path: &Path, body: &str) {
    let mut child = Command::new("/bin/sh")
        .args([
            "-c",
            r#"tmp="$1.$$"; cat > "$tmp" && chmod 0755 "$tmp" && mv "$tmp" "$1""#,
            "sh",
        ])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .expect("spawn script installer");
    let mut stdin = child.stdin.take().expect("installer stdin");
    stdin.write_all(body.as_bytes()).expect("write script");
    drop(stdin);
    assert!(child.wait().expect("wait installer").success());
}

fn overwrite_script_in_place(path: &Path, body: &str) {
    let mut child = Command::new("/bin/sh")
        .args(["-c", r#"cat > "$1" && chmod 0755 "$1""#, "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .expect("spawn script overwriter");
    let mut stdin = child.stdin.take().expect("overwriter stdin");
    stdin.write_all(body.as_bytes()).expect("write script");
    drop(stdin);
    assert!(child.wait().expect("wait overwriter").success());
}

fn fake_agy_script(honors: bool, rev: &str) -> String {
    let mode = if honors { "honors" } else { "ignore" };
    format!(
        r#"#!/bin/sh
# rev={rev}
set -eu
fake_dir="$FAKE_DIR"
app_dir=""
case "${{1:-}}" in
  --app_data_dir=*)
    app_dir="${{1#--app_data_dir=}}"
    shift
    ;;
esac
if [ "${{1:-}}" = "conversations" ] && [ "${{2:-}}" = "list" ]; then
  printf '%s\n' "$$" >> "$fake_dir/probes.log"
  if [ -f "$fake_dir/gate.hold" ]; then
    : > "$fake_dir/gate.asked"
    while [ ! -f "$fake_dir/gate.open" ] && [ -d "$fake_dir" ]; do
      sleep 0.02
    done
  fi
  if [ -f "$fake_dir/gate.indexed" ]; then
    n=$(wc -l < "$fake_dir/probes.log" | tr -d ' \t')
    : > "$fake_dir/gate.asked.$n"
    while [ ! -f "$fake_dir/gate.open.$n" ] && [ -d "$fake_dir" ]; do
      sleep 0.02
    done
  fi
  printf 'ID  SIZE  MODIFIED  STATUS  TITLE\n'
  if [ "{mode}" = "honors" ] && [ -n "$app_dir" ]; then
    conv_dir="$HOME/.gemini/$app_dir/conversations"
    if [ -d "$conv_dir" ]; then
      for f in "$conv_dir"/*.db; do
        [ -e "$f" ] || continue
        base="${{f##*/}}"
        printf '%s  0 B  -  idle  (untitled)\n' "${{base%.db}}"
      done
    fi
  fi
  exit 0
fi
printf '%s\n' "$*" >> "$fake_dir/starts.log"
printf 'acct=ok\n'
"#
    )
}

fn wait_until(what: &str, mut predicate: impl FnMut() -> bool) {
    let started = Instant::now();
    while !predicate() {
        assert!(started.elapsed() < TIMEOUT, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn slow_but_correct_probe_succeeds_and_later_start_checks_again() {
    let sandbox = ProbeSandbox::new("slow-and-fresh");
    let agy = sandbox.agy_path();
    install_script(&agy, &fake_agy_script(true, "v1"));
    sandbox.write_config(&agy);

    sandbox.arm_gate();
    let child = Running(
        sandbox
            .wrapper()
            .args(["antigravity", "-p", "hi"])
            .spawn()
            .expect("spawn slow wrapper"),
    );
    wait_until("slow probe to reach gate", || sandbox.gate_asked());
    thread::sleep(Duration::from_millis(150));
    sandbox.open_gate();
    let first = child.output();
    sandbox.disarm_gate();
    assert_eq!(first.status.code(), Some(0), "{}", text(&first.stderr));
    assert_eq!(text(&first.stdout).trim(), "acct=ok");
    assert_eq!(sandbox.probe_count(), 1);

    let (second, reprobed) = sandbox.run_print_with_armed_gate();
    assert_eq!(second.status.code(), Some(0), "{}", text(&second.stderr));
    assert_eq!(text(&second.stdout).trim(), "acct=ok");
    assert!(
        reprobed,
        "non-overlapping start must run a fresh check instead of reusing a saved pass"
    );
    assert_eq!(sandbox.probe_count(), 2);
    assert_eq!(sandbox.start_count(), 2);
}

#[test]
fn several_starts_at_once_run_the_probe_only_once() {
    let sandbox = ProbeSandbox::new("parallel");
    let agy = sandbox.agy_path();
    install_script(&agy, &fake_agy_script(true, "v1"));
    sandbox.write_config(&agy);
    sandbox.arm_gate();

    let children: Vec<_> = (0..4)
        .map(|_| {
            Running(
                sandbox
                    .wrapper()
                    .args(["antigravity", "-p", "hi"])
                    .spawn()
                    .expect("spawn parallel wrapper"),
            )
        })
        .collect();

    wait_until("first probe to reach gate", || sandbox.gate_asked());
    thread::sleep(Duration::from_millis(200));
    sandbox.open_gate();

    for (i, child) in children.into_iter().enumerate() {
        let output = child.output();
        assert_eq!(
            output.status.code(),
            Some(0),
            "parallel start {i}: {}",
            text(&output.stderr)
        );
        assert_eq!(text(&output.stdout).trim(), "acct=ok");
    }
    assert_eq!(
        sandbox.probe_count(),
        1,
        "parallel starts ran the probe more than once"
    );
    assert_eq!(sandbox.start_count(), 4);

    sandbox.disarm_gate();
    let later = sandbox.run_print();
    assert_eq!(later.status.code(), Some(0), "{}", text(&later.stderr));
    assert_eq!(sandbox.probe_count(), 2);
    assert_eq!(sandbox.start_count(), 5);
}

#[test]
fn wrong_folder_listed_refuses_to_start() {
    let sandbox = ProbeSandbox::new("wrong-folder");
    let agy = sandbox.agy_path();
    install_script(&agy, &fake_agy_script(false, "v1"));
    sandbox.write_config(&agy);

    for attempt in 1..=2 {
        let output = sandbox.run_print();
        assert_ne!(output.status.code(), Some(0), "attempt {attempt}");
        let stderr = text(&output.stderr);
        assert!(
            stderr.contains("ignores --app_data_dir"),
            "attempt {attempt}: {stderr}"
        );
        assert_eq!(sandbox.start_count(), 0, "attempt {attempt}");
    }
    assert_eq!(sandbox.probe_count(), 2);
}

#[test]
fn agy_replaced_after_pass_is_rechecked() {
    let sandbox = ProbeSandbox::new("replaced");
    let agy = sandbox.agy_path();
    install_script(&agy, &fake_agy_script(true, "v1"));
    sandbox.write_config(&agy);

    let first = sandbox.run_print();
    assert_eq!(first.status.code(), Some(0), "{}", text(&first.stderr));
    assert_eq!(sandbox.probe_count(), 1);
    assert_eq!(sandbox.start_count(), 1);

    install_script(&agy, &fake_agy_script(false, "v2"));
    let second = sandbox.run_print();
    assert_ne!(second.status.code(), Some(0));
    let second_err = text(&second.stderr);
    assert!(
        second_err.contains("ignores --app_data_dir"),
        "{second_err}"
    );
    assert_eq!(sandbox.probe_count(), 2);
    assert_eq!(sandbox.start_count(), 1);

    install_script(&agy, &fake_agy_script(true, "v3"));
    let third = sandbox.run_print();
    assert_eq!(third.status.code(), Some(0), "{}", text(&third.stderr));
    assert_eq!(sandbox.probe_count(), 3);
    assert_eq!(sandbox.start_count(), 2);

    overwrite_script_in_place(&agy, &fake_agy_script(false, "v4"));
    let fourth = sandbox.run_print();
    assert_ne!(fourth.status.code(), Some(0));
    let fourth_err = text(&fourth.stderr);
    assert!(
        fourth_err.contains("ignores --app_data_dir"),
        "{fourth_err}"
    );
    assert_eq!(sandbox.probe_count(), 4);
    assert_eq!(sandbox.start_count(), 2);
}

#[test]
fn shim_target_replaced_after_pass_is_rechecked() {
    let sandbox = ProbeSandbox::new("shim-replaced");
    let real_agy = sandbox.root.join("real-agy");
    let shim = sandbox.agy_path();
    install_script(&real_agy, &fake_agy_script(true, "v1"));
    let body = format!("#!/bin/sh\nexec '{}' \"$@\"\n", real_agy.display());
    install_script(&shim, &body);
    sandbox.write_config(&shim);

    let first = sandbox.run_print();
    assert_eq!(first.status.code(), Some(0), "{}", text(&first.stderr));
    assert_eq!(sandbox.probe_count(), 1);

    install_script(&real_agy, &fake_agy_script(false, "v2"));
    let second = sandbox.run_print();
    assert_ne!(second.status.code(), Some(0));
    let second_err = text(&second.stderr);
    assert!(
        second_err.contains("ignores --app_data_dir"),
        "{second_err}"
    );
    assert_eq!(sandbox.probe_count(), 2);
    assert_eq!(sandbox.start_count(), 1);
}

#[test]
fn unanswered_probe_refuses_to_start_and_says_what_to_do_next() {
    let sandbox = ProbeSandbox::new("unanswered");
    let agy = sandbox.agy_path();
    install_script(&agy, "");
    sandbox.write_config(&agy);

    let output = sandbox.run_print();
    assert_ne!(output.status.code(), Some(0));
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains("conversations list did not answer"),
        "{stderr}"
    );
    assert!(!stderr.contains("ignores --app_data_dir"), "{stderr}");
    assert!(
        stderr.contains("run `") && stderr.contains("conversations list`"),
        "error should tell the user what to run next: {stderr}"
    );
    assert_eq!(sandbox.start_count(), 0);
}

const PAD_HEAD_LINE: &str = "# 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n";
const PAD_TAIL_LINE: &str = "# fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210\n";

type LauncherSetup = fn(&ProbeSandbox, &Path) -> Box<dyn FnOnce()>;

fn replace_with_broken(path: PathBuf) -> Box<dyn FnOnce()> {
    Box::new(move || {
        install_script(&path, &fake_agy_script(false, "v2"));
    })
}

fn restore_mtime(reference: &Path, target: &Path) {
    let status = Command::new("touch")
        .arg("-r")
        .arg(reference)
        .arg(target)
        .status()
        .expect("run touch -r");
    assert!(status.success(), "touch -r failed");
}

fn padded_agy_script(honors: bool) -> String {
    let pad_head = PAD_HEAD_LINE.repeat(120);
    let pad_tail = PAD_TAIL_LINE.repeat(1000);
    let body = fake_agy_script(honors, "v1");
    let rest = body.strip_prefix("#!/bin/sh\n").expect("shebang");
    format!("#!/bin/sh\n{pad_head}{rest}{pad_tail}")
}

fn install_compiled_launcher(path: &Path, target_file: &Path, scratch: &Path) {
    let src = scratch.join("launcher.c");
    let tmp = scratch.join("launcher.bin");
    let target = target_file
        .display()
        .to_string()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let code = format!(
        r#"#include <stdio.h>
#include <string.h>
#include <unistd.h>

int main(int argc, char **argv) {{
    (void)argc;
    char buf[4096];
    FILE *f = fopen("{target}", "r");
    if (!f || !fgets(buf, sizeof(buf), f)) {{
        return 127;
    }}
    fclose(f);
    size_t n = strlen(buf);
    while (n > 0 && (buf[n - 1] == '\n' || buf[n - 1] == '\r')) {{
        buf[--n] = '\0';
    }}
    execv(buf, argv);
    return 127;
}}
"#
    );
    fs::write(&src, code).expect("write launcher.c");
    let status = Command::new("cc")
        .args(["-O2", "-o"])
        .arg(&tmp)
        .arg(&src)
        .status()
        .expect("compile launcher");
    assert!(status.success(), "cc failed compiling launcher");
    fs::rename(&tmp, path).expect("install compiled launcher");
}

#[test]
fn compiled_launcher_catches_agy_update() {
    let sandbox = ProbeSandbox::new("compiled-launcher");
    let v1 = sandbox.root.join("agy-1.6.4");
    let v2 = sandbox.root.join("agy-1.6.5");
    let active = sandbox.root.join("active-target");
    let launcher = sandbox.agy_path();
    install_script(&v1, &fake_agy_script(true, "v1"));
    install_script(&v2, &fake_agy_script(false, "v2"));
    fs::write(&active, format!("{}\n", v1.display())).expect("select v1");
    install_compiled_launcher(&launcher, &active, &sandbox.temp);
    sandbox.write_config(&launcher);

    let first = sandbox.run_print();
    assert_eq!(first.status.code(), Some(0), "{}", text(&first.stderr));
    assert_eq!(text(&first.stdout).trim(), "acct=ok");
    assert_eq!(sandbox.start_count(), 1);

    fs::write(&active, format!("{}\n", v2.display())).expect("select v2");
    let second = sandbox.run_print();
    assert_ne!(
        second.status.code(),
        Some(0),
        "compiled launcher missed update to broken agy"
    );
    let err = text(&second.stderr);
    assert!(err.contains("ignores --app_data_dir"), "{err}");
    assert_eq!(sandbox.start_count(), 1);
}

#[test]
fn unchanged_shell_launchers_catch_agy_update() {
    let mut failures = Vec::new();
    let cases: &[(&str, LauncherSetup)] = &[
        ("home_local_bin", |sandbox, shim| {
            let dir = sandbox.home.join(".local").join("bin");
            fs::create_dir_all(&dir).expect("mkdir .local/bin");
            let real = dir.join("agy");
            install_script(&real, &fake_agy_script(true, "v1"));
            let body = "#!/bin/sh\nexec \"$HOME/.local/bin/agy\" \"$@\"\n";
            install_script(shim, body);
            replace_with_broken(real)
        }),
        ("path_other_name", |sandbox, shim| {
            let real = sandbox.bin.join("agy-real");
            install_script(&real, &fake_agy_script(true, "v1"));
            install_script(shim, "#!/bin/sh\nexec agy-real \"$@\"\n");
            replace_with_broken(real)
        }),
        ("dirname_relative", |sandbox, shim| {
            let real = sandbox.bin.join("agy.bin");
            install_script(&real, &fake_agy_script(true, "v1"));
            let body = "#!/bin/sh\nexec \"$(dirname \"$0\")/agy.bin\" \"$@\"\n";
            install_script(shim, body);
            replace_with_broken(real)
        }),
        ("cd_and_dot_slash", |sandbox, shim| {
            let other = sandbox.root.join("other");
            fs::create_dir_all(&other).expect("mkdir other");
            let real = other.join("agy");
            install_script(&real, &fake_agy_script(true, "v1"));
            let dir = other.display();
            let body = format!("#!/bin/sh\ncd '{dir}' && exec ./agy \"$@\"\n");
            install_script(shim, &body);
            replace_with_broken(real)
        }),
        ("script_to_script", |sandbox, shim| {
            let mid = sandbox.root.join("shim-mid");
            let real = sandbox.root.join("real-agy");
            install_script(&real, &fake_agy_script(true, "v1"));
            let real_path = real.display();
            let mid_path = mid.display();
            let mid_body = format!("#!/bin/sh\nexec '{real_path}' \"$@\"\n");
            let shim_body = format!("#!/bin/sh\nexec '{mid_path}' \"$@\"\n");
            install_script(&mid, &mid_body);
            install_script(shim, &shim_body);
            replace_with_broken(real)
        }),
        ("settings_file", |sandbox, shim| {
            let v1 = sandbox.root.join("agy-v1");
            let v2 = sandbox.root.join("agy-v2");
            let cfg = sandbox.root.join("active-target");
            install_script(&v1, &fake_agy_script(true, "v1"));
            install_script(&v2, &fake_agy_script(false, "v2"));
            fs::write(&cfg, format!("{}\n", v1.display())).expect("write cfg");
            let body = format!(
                "#!/bin/sh\nread -r target < '{}'\nexec \"$target\" \"$@\"\n",
                cfg.display()
            );
            install_script(shim, &body);
            Box::new(move || {
                fs::write(&cfg, format!("{}\n", v2.display())).expect("update cfg");
            })
        }),
        ("over_64kib_script", |sandbox, shim| {
            let real = sandbox.root.join("real-agy");
            install_script(&real, &fake_agy_script(true, "v1"));
            let pad = PAD_HEAD_LINE.repeat(1050);
            let real_path = real.display();
            let body = format!("#!/bin/sh\n{pad}exec '{real_path}' \"$@\"\n");
            install_script(shim, &body);
            replace_with_broken(real)
        }),
    ];

    for (name, setup) in cases {
        let sandbox = ProbeSandbox::new(name);
        let shim = sandbox.agy_path();
        let update = setup(&sandbox, &shim);
        sandbox.write_config(&shim);

        let first = sandbox.run_print();
        assert_eq!(
            first.status.code(),
            Some(0),
            "{name} first start: {}",
            text(&first.stderr)
        );
        assert_eq!(sandbox.start_count(), 1, "{name}");

        update();
        let second = sandbox.run_print();
        let err = text(&second.stderr);
        if second.status.code() == Some(0)
            || !err.contains("ignores --app_data_dir")
            || sandbox.start_count() != 1
        {
            failures.push(format!(
                "{name}: code={:?}, starts={}, stderr={err:?}",
                second.status.code(),
                sandbox.start_count()
            ));
        }
    }

    let sandbox = ProbeSandbox::new("env-var-target");
    let v1 = sandbox.root.join("agy-v1");
    let v2 = sandbox.root.join("agy-v2");
    let shim = sandbox.agy_path();
    install_script(&v1, &fake_agy_script(true, "v1"));
    install_script(&v2, &fake_agy_script(false, "v2"));
    install_script(&shim, "#!/bin/sh\nexec \"$AGY_TARGET\" \"$@\"\n");
    sandbox.write_config(&shim);

    let first = Running(
        sandbox
            .wrapper()
            .env("AGY_TARGET", &v1)
            .args(["antigravity", "-p", "hi"])
            .spawn()
            .expect("spawn env v1"),
    )
    .output();
    assert_eq!(first.status.code(), Some(0), "{}", text(&first.stderr));
    let second = Running(
        sandbox
            .wrapper()
            .env("AGY_TARGET", &v2)
            .args(["antigravity", "-p", "hi"])
            .spawn()
            .expect("spawn env v2"),
    )
    .output();
    let err = text(&second.stderr);
    if second.status.code() == Some(0)
        || !err.contains("ignores --app_data_dir")
        || sandbox.start_count() != 1
    {
        failures.push(format!(
            "env_var_target: code={:?}, starts={}, stderr={err:?}",
            second.status.code(),
            sandbox.start_count()
        ));
    }

    assert!(
        failures.is_empty(),
        "launchers missed agy update:\n{}",
        failures.join("\n")
    );
}

#[test]
fn in_place_overwrite_with_restored_mtime_is_refused() {
    for (name, v1, v2) in [
        (
            "small-restored-mtime",
            fake_agy_script(true, "v1"),
            fake_agy_script(false, "v1"),
        ),
        (
            "large-restored-mtime",
            padded_agy_script(true),
            padded_agy_script(false),
        ),
    ] {
        assert_eq!(v1.len(), v2.len(), "{name} should keep byte size identical");
        let sandbox = ProbeSandbox::new(name);
        let agy = sandbox.agy_path();
        let stamp_ref = sandbox.root.join("mtime-ref");
        install_script(&agy, &v1);
        fs::write(&stamp_ref, "").expect("create mtime ref");
        restore_mtime(&agy, &stamp_ref);
        sandbox.write_config(&agy);

        let first = sandbox.run_print();
        assert_eq!(
            first.status.code(),
            Some(0),
            "{name}: {}",
            text(&first.stderr)
        );
        assert_eq!(sandbox.start_count(), 1, "{name}");

        overwrite_script_in_place(&agy, &v2);
        restore_mtime(&stamp_ref, &agy);
        let second = sandbox.run_print();
        assert_ne!(
            second.status.code(),
            Some(0),
            "{name} missed in-place overwrite with restored mtime"
        );
        let err = text(&second.stderr);
        assert!(err.contains("ignores --app_data_dir"), "{name}: {err}");
        assert_eq!(sandbox.start_count(), 1, "{name}");
    }
}

#[test]
fn hard_link_during_probe_does_not_fail_start() {
    let sandbox = ProbeSandbox::new("hard-link");
    let agy = sandbox.agy_path();
    install_script(&agy, &fake_agy_script(true, "v1"));
    sandbox.write_config(&agy);
    fs::write(sandbox.fake.join("gate.indexed"), "").expect("arm indexed gate");

    let mut child = Running(
        sandbox
            .wrapper()
            .args(["antigravity", "-p", "hi"])
            .spawn()
            .expect("spawn wrapper"),
    );

    let started = Instant::now();
    let mut handled = 0usize;
    loop {
        let next = handled + 1;
        let asked = sandbox.fake.join(format!("gate.asked.{next}"));
        if asked.exists() {
            thread::sleep(Duration::from_millis(25));
            let link = sandbox.root.join(format!("agy-link-{next}"));
            fs::hard_link(&agy, &link).expect("create hard link");
            let open = sandbox.fake.join(format!("gate.open.{next}"));
            fs::write(open, "").expect("open indexed gate");
            handled = next;
        }
        if child.try_wait().expect("poll wrapper").is_some() {
            break;
        }
        assert!(started.elapsed() < TIMEOUT, "hard-link probe start hung");
        thread::sleep(Duration::from_millis(10));
    }

    let output = child.output();
    assert_eq!(
        output.status.code(),
        Some(0),
        "hard link during probe failed start: {}",
        text(&output.stderr)
    );
    assert_eq!(text(&output.stdout).trim(), "acct=ok");
    assert_eq!(sandbox.probe_count(), 1);
    assert_eq!(sandbox.start_count(), 1);
}

#[test]
fn stale_usage_start_with_broken_agy_probes_only_once() {
    let sandbox = ProbeSandbox::new("stale-once");
    let agy = sandbox.agy_path();
    install_script(&agy, &fake_agy_script(false, "v1"));
    sandbox.write_config(&agy);
    sandbox.make_stale();

    let output = sandbox.run_print();
    assert_ne!(output.status.code(), Some(0));
    let err = text(&output.stderr);
    assert!(err.contains("ignores --app_data_dir"), "{err}");
    assert_eq!(sandbox.start_count(), 0);
    assert_eq!(
        sandbox.probe_count(),
        1,
        "one start probed a failing agy more than once"
    );
}

enum Selection {
    Direct,
    File,
    Environment,
}

fn check_overlapping_update(selection: Selection) {
    let sandbox = ProbeSandbox::new("overlap");
    let agy = sandbox.agy_path();
    let good = sandbox.bin.join("good");
    let bad = sandbox.bin.join("bad");
    let target = sandbox.fake.join("target");
    let honoring = fake_agy_script(true, "old");
    let ignoring = fake_agy_script(false, "new").replace("acct=ok", "acct=default");
    install_script(&good, &honoring);
    install_script(&bad, &ignoring);
    match selection {
        Selection::Direct => install_script(&agy, &honoring),
        Selection::File => {
            fs::write(&target, good.as_os_str().as_encoded_bytes()).expect("write launcher target");
            install_script(
                &agy,
                "#!/bin/sh\nexec \"$(cat \"$FAKE_DIR/target\")\" \"$@\"\n",
            );
        }
        Selection::Environment => install_script(&agy, "#!/bin/sh\nexec \"$AGY_TARGET\" \"$@\"\n"),
    }
    sandbox.write_config(&agy);
    let start = |binary: &Path| {
        Running(
            sandbox
                .wrapper()
                .env("AGY_TARGET", binary)
                .args(["antigravity", "-p", "hi"])
                .spawn()
                .expect("start wrapper"),
        )
    };
    sandbox.arm_gate();
    let first = start(&good);
    wait_until("old version inside check", || sandbox.gate_asked());
    match selection {
        Selection::Direct => install_script(&agy, &ignoring),
        Selection::File => {
            fs::write(target, bad.as_os_str().as_encoded_bytes()).expect("write launcher target")
        }
        Selection::Environment => {}
    }
    let second = start(&bad);
    // A buggy follower waits for the first check instead of entering its own.
    // Release it too, so we can assert which account it actually started.
    let waiting = Instant::now();
    while sandbox.probe_count() < 2 && waiting.elapsed() < Duration::from_secs(2) {
        thread::sleep(Duration::from_millis(10));
    }
    sandbox.open_gate();
    let later = second.output();
    let earlier = first.output();
    assert!(earlier.status.success(), "{}", text(&earlier.stderr));
    assert!(
        !later.status.success() && text(&later.stderr).contains("ignores --app_data_dir"),
        "later start: {:?}, stdout={}, stderr={}, probes={}, launches={}",
        later.status,
        text(&later.stdout),
        text(&later.stderr),
        sandbox.probe_count(),
        sandbox.start_count()
    );
    assert_eq!(sandbox.probe_count(), 2);
    assert_eq!(sandbox.start_count(), 1);
}

#[test]
fn overlapping_direct_update() {
    check_overlapping_update(Selection::Direct);
}

#[test]
fn overlapping_file_selected_update() {
    check_overlapping_update(Selection::File);
}

#[test]
fn overlapping_environment_targets() {
    check_overlapping_update(Selection::Environment);
}
