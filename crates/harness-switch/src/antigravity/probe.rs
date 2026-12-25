//! Verifies that `agy` honors `--app_data_dir` before starting an added account, using a longer
//! wait and sharing one live check across overlapping starts without saving a pass across starts.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::paths::Paths;
use crate::proc::{self, Output};

const PROBE_CONVERSATION: &str = "00000000-0000-4000-8000-00000000a9e0";
const PROBE_WAIT: Duration = Duration::from_secs(30);
const LOCK_GRACE: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(20);
const FLIGHT_VERSION: u32 = 1;

static PROCESS_VERDICTS: ProcessVerdicts = ProcessVerdicts::new();
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HonoredProof(());

/// Outcome of probing `agy conversations list`. Only [`ProbeVerdict::Honored`] permits starting
/// an added account or publishing a shared in-flight pass.
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProbeVerdict {
    Honored(HonoredProof),
    Ignored,
    Unanswered { waited: Duration, timed_out: bool },
    Unknown(String),
}

impl ProbeVerdict {
    pub(crate) fn into_result(self, program: &OsStr) -> Result<HonoredProof, String> {
        let display = Path::new(program).display();
        match self {
            Self::Honored(proof) => Ok(proof),
            Self::Ignored => Err(
                "this agy version ignores --app_data_dir, so accounts would share one sign-in; \
                 not starting it. Use agy's default account only, or install an agy version that \
                 honors --app_data_dir (google-antigravity/antigravity-cli#155)"
                    .to_owned(),
            ),
            Self::Unanswered {
                waited,
                timed_out: true,
            } => Err(format!(
                "cannot check agy's per-account home: {display} conversations list did not answer \
                 within {}; wait for the machine to settle and retry, or run `{display} \
                 conversations list` to see why it hangs",
                format_wait(waited)
            )),
            Self::Unanswered {
                timed_out: false, ..
            } => Err(format!(
                "cannot check agy's per-account home: {display} conversations list did not answer; \
                 check that `{display}` is installed and executable, or run `{display} \
                 conversations list` to see why it fails"
            )),
            Self::Unknown(reason) => Err(format!(
                "cannot check agy's per-account home: {reason}; run `{display} conversations list` \
                 to check that agy works, then retry"
            )),
        }
    }
}

fn format_wait(waited: Duration) -> String {
    if waited.as_secs() > 0 && waited.subsec_millis() == 0 {
        format!("{}s", waited.as_secs())
    } else {
        format!("{}ms", waited.as_millis())
    }
}

fn stalled_lock_notice(program: &OsStr, lock_wait: Duration) -> String {
    format!(
        "harness-switch: another {} home check did not finish within {}; running a check directly",
        Path::new(program).display(),
        format_wait(lock_wait)
    )
}

struct ProcessVerdicts {
    slots: Mutex<BTreeMap<String, Arc<OnceLock<Result<(), String>>>>>,
}

impl ProcessVerdicts {
    const fn new() -> Self {
        Self {
            slots: Mutex::new(BTreeMap::new()),
        }
    }

    fn get_or_verify(
        &self,
        key: &str,
        verify: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        let slot = {
            let mut map = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
            Arc::clone(
                map.entry(key.to_owned())
                    .or_insert_with(|| Arc::new(OnceLock::new())),
            )
        };
        slot.get_or_init(verify).clone()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FlightState {
    version: u32,
    running: Option<String>,
    honored: Option<String>,
    failed: Option<String>,
    timed_out: Option<String>,
    timed_out_ms: Option<u64>,
}

impl FlightState {
    fn started(id: String, previous_honored: Option<String>) -> Self {
        Self {
            version: FLIGHT_VERSION,
            running: Some(id),
            honored: previous_honored,
            failed: None,
            timed_out: None,
            timed_out_ms: None,
        }
    }

    fn honored(id: String, _proof: HonoredProof) -> Self {
        Self {
            version: FLIGHT_VERSION,
            running: None,
            honored: Some(id),
            failed: None,
            timed_out: None,
            timed_out_ms: None,
        }
    }

    fn failed(id: String) -> Self {
        Self {
            version: FLIGHT_VERSION,
            running: None,
            honored: None,
            failed: Some(id),
            timed_out: None,
            timed_out_ms: None,
        }
    }

    fn timed_out(id: String, waited: Duration) -> Self {
        Self {
            version: FLIGHT_VERSION,
            running: None,
            honored: None,
            failed: None,
            timed_out: Some(id),
            timed_out_ms: u64::try_from(waited.as_millis()).ok(),
        }
    }
}

struct FlightFiles {
    lock: PathBuf,
    state: PathBuf,
    prefix: String,
}

impl FlightFiles {
    fn new(state_dir: &Path, key: &str) -> Self {
        let prefix = format!("antigravity-probe-{key}");
        Self {
            lock: state_dir.join(format!("{prefix}.lock")),
            state: state_dir.join(format!("{prefix}.flight")),
            prefix,
        }
    }
}

pub(crate) fn override_still_works(program: &OsStr) -> Result<(), String> {
    let key = flight_key(program);
    PROCESS_VERDICTS.get_or_verify(&key, || {
        let state_dir = Paths::from_env().ok().map(|paths| paths.state_dir);
        let lock_wait = PROBE_WAIT + LOCK_GRACE;
        verify_with_runner(
            program,
            state_dir.as_deref(),
            PROBE_WAIT,
            lock_wait,
            |cmd, wait| proc::ask(cmd, "", wait, |_| true),
            |notice| eprintln!("{notice}"),
        )
    })
}

fn verify_with_runner(
    program: &OsStr,
    state_dir: Option<&Path>,
    wait: Duration,
    lock_wait: Duration,
    mut run_probe: impl FnMut(&Command, Duration) -> Option<Output>,
    mut on_stalled: impl FnMut(&str),
) -> Result<(), String> {
    let Some(dir) = state_dir else {
        return probe_once(program, wait, &mut run_probe)
            .into_result(program)
            .map(|_| ());
    };
    let key = flight_key(program);
    let files = FlightFiles::new(dir, &key);
    let Ok(lock) = open_lock_file(dir, &files.lock) else {
        return probe_once(program, wait, &mut run_probe)
            .into_result(program)
            .map(|_| ());
    };

    let wait_started = Instant::now();
    let mut watched_id: Option<String> = None;
    loop {
        match lock.try_lock() {
            Ok(()) => {
                if let Some(outcome) =
                    watched_outcome(watched_id.as_deref(), &files.state, program, wait)
                {
                    return outcome;
                }
                return run_as_leader(dir, &files, program, wait, &mut run_probe);
            }
            Err(TryLockError::WouldBlock) => {
                if let Some(state) = read_flight(&files.state) {
                    if let Some(outcome) =
                        watched_outcome_from_state(watched_id.as_deref(), &state, program, wait)
                    {
                        return outcome;
                    }
                    if watched_id.is_none() || state.running != watched_id {
                        watched_id = state.running;
                    }
                }
                if wait_started.elapsed() >= lock_wait {
                    let notice = stalled_lock_notice(program, lock_wait);
                    on_stalled(&notice);
                    return probe_once(program, wait, &mut run_probe)
                        .into_result(program)
                        .map(|_| ());
                }
                let remaining = lock_wait.saturating_sub(wait_started.elapsed());
                thread::sleep(POLL_INTERVAL.min(remaining));
            }
            Err(TryLockError::Error(_)) => {
                return probe_once(program, wait, &mut run_probe)
                    .into_result(program)
                    .map(|_| ());
            }
        }
    }
}

fn watched_outcome(
    watched_id: Option<&str>,
    state_path: &Path,
    program: &OsStr,
    wait: Duration,
) -> Option<Result<(), String>> {
    let state = read_flight(state_path)?;
    watched_outcome_from_state(watched_id, &state, program, wait)
}

fn watched_outcome_from_state(
    watched_id: Option<&str>,
    state: &FlightState,
    program: &OsStr,
    wait: Duration,
) -> Option<Result<(), String>> {
    let watched = watched_id?;
    if state.honored.as_deref() == Some(watched) {
        return Some(Ok(()));
    }
    if state.timed_out.as_deref() == Some(watched)
        && state
            .timed_out_ms
            .is_some_and(|ms| u128::from(ms) >= wait.as_millis())
    {
        let verdict = ProbeVerdict::Unanswered {
            waited: wait,
            timed_out: true,
        };
        return Some(verdict.into_result(program).map(|_| ()));
    }
    None
}

fn run_as_leader(
    state_dir: &Path,
    files: &FlightFiles,
    program: &OsStr,
    wait: Duration,
    run_probe: &mut impl FnMut(&Command, Duration) -> Option<Output>,
) -> Result<(), String> {
    let id = next_flight_id();
    let previous_honored = read_flight(&files.state).and_then(|state| state.honored);
    let _ = write_flight(
        state_dir,
        files,
        &FlightState::started(id.clone(), previous_honored),
    );

    let verdict = probe_once(program, wait, run_probe);
    match verdict {
        ProbeVerdict::Honored(proof) => {
            let _ = write_flight(state_dir, files, &FlightState::honored(id, proof));
            Ok(())
        }
        ProbeVerdict::Unanswered {
            waited,
            timed_out: true,
        } => {
            let _ = write_flight(state_dir, files, &FlightState::timed_out(id, waited));
            ProbeVerdict::Unanswered {
                waited,
                timed_out: true,
            }
            .into_result(program)
            .map(|_| ())
        }
        other => {
            let _ = write_flight(state_dir, files, &FlightState::failed(id));
            other.into_result(program).map(|_| ())
        }
    }
}

fn next_flight_id() -> String {
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{}-{n}-{nanos}", std::process::id())
}

struct ProbeDir(PathBuf);

impl ProbeDir {
    fn create() -> io::Result<Self> {
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let probe = Self(std::env::temp_dir().join(format!(
            "harness-switch-agy-probe-{}-{n}",
            std::process::id()
        )));
        let _ = fs::remove_dir_all(&probe.0);
        let conversations = probe.0.join("conversations");
        fs::create_dir_all(&conversations)?;
        let file = conversations.join(format!("{PROBE_CONVERSATION}.db"));
        fs::write(file, b"")?;
        Ok(probe)
    }
}

impl Drop for ProbeDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn probe_once(
    program: &OsStr,
    wait: Duration,
    run_probe: &mut impl FnMut(&Command, Duration) -> Option<Output>,
) -> ProbeVerdict {
    let probe = match ProbeDir::create() {
        Ok(probe) => probe,
        Err(error) => {
            return ProbeVerdict::Unknown(format!("cannot create probe folder: {error}"));
        }
    };
    let flag = match super::app_data_dir_flag(None, &probe.0) {
        Ok(flag) => flag,
        Err(error) => return ProbeVerdict::Unknown(error),
    };
    let mut command = Command::new(program);
    command
        .arg(flag)
        .args(["conversations", "list"])
        .env("DBUS_SESSION_BUS_ADDRESS", "disabled:");
    let started = Instant::now();
    let Some(output) = run_probe(&command, wait) else {
        return ProbeVerdict::Unanswered {
            waited: wait,
            timed_out: started.elapsed() >= wait,
        };
    };
    classify_output(program, &output)
}

fn classify_output(program: &OsStr, output: &Output) -> ProbeVerdict {
    if String::from_utf8_lossy(&output.stdout).contains(PROBE_CONVERSATION) {
        return ProbeVerdict::Honored(HonoredProof(()));
    }
    if output.stdout.is_empty() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if let Some(detail) = stderr.lines().map(str::trim).find(|line| !line.is_empty()) {
            return ProbeVerdict::Unknown(format!(
                "{} conversations list failed: {detail}",
                Path::new(program).display()
            ));
        }
    }
    ProbeVerdict::Ignored
}

fn open_lock_file(state_dir: &Path, lock_path: &Path) -> io::Result<File> {
    fs::create_dir_all(state_dir)?;
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path)
}

fn read_flight(path: &Path) -> Option<FlightState> {
    let bytes = fs::read(path).ok()?;
    let state = serde_json::from_slice::<FlightState>(&bytes).ok()?;
    (state.version == FLIGHT_VERSION).then_some(state)
}

fn write_flight(state_dir: &Path, files: &FlightFiles, state: &FlightState) -> io::Result<()> {
    fs::create_dir_all(state_dir)?;
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp = state_dir.join(format!("{}.{}.{n}.tmp", files.prefix, std::process::id()));
    let bytes = serde_json::to_vec(state).map_err(io::Error::other)?;
    fs::write(&temp, bytes)?;
    fs::rename(&temp, &files.state).inspect_err(|_| {
        let _ = fs::remove_file(&temp);
    })
}

fn flight_key(program: &OsStr) -> String {
    const FNV_OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    let resolved = resolve_program(program).unwrap_or_else(|| PathBuf::from(program));
    let mut hash = FNV_OFFSET;
    hash = fnv_field(hash, resolved.as_os_str().as_encoded_bytes());
    if let Some(home) = std::env::var_os("HOME") {
        hash = fnv_field(hash, home.as_encoded_bytes());
    }
    format!("{hash:032x}")
}

fn resolve_program(program: &OsStr) -> Option<PathBuf> {
    let path = Path::new(program);
    if path.components().count() > 1 {
        if path.is_relative()
            && let Ok(cwd) = std::env::current_dir()
        {
            return Some(cwd.join(path));
        }
        return Some(path.to_path_buf());
    }
    let mut named = OsString::from(program);
    named.push(std::env::consts::EXE_SUFFIX);
    let own_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .filter(|_| cfg!(windows));
    let path_env = std::env::var_os("PATH")?;
    own_dir
        .into_iter()
        .chain(std::env::split_paths(&path_env))
        .flat_map(|dir| [dir.join(path), dir.join(&named)])
        .find(|candidate| is_executable_path(candidate))
}

fn is_executable_path(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| is_executable(&meta))
}

#[cfg(unix)]
fn is_executable(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.is_file() && (meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(meta: &fs::Metadata) -> bool {
    meta.is_file()
}

fn fnv_field(mut hash: u128, bytes: &[u8]) -> u128 {
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    hash = fnv1a_128(hash, &len.to_le_bytes());
    fnv1a_128(hash, bytes)
}

fn fnv1a_128(mut hash: u128, bytes: &[u8]) -> u128 {
    const FNV_PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    for &byte in bytes {
        hash ^= u128::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;
    use crate::scratch::Scratch;

    #[test]
    fn verdict_distinguishes_all_outcomes_and_names_next_steps() {
        assert_eq!(PROBE_WAIT, Duration::from_secs(30));

        let prog = OsStr::new("/usr/local/bin/agy");
        let planted = Output {
            stdout: format!("ID\n{PROBE_CONVERSATION}  0 B\n").into_bytes(),
            stderr: Vec::new(),
        };
        assert!(matches!(
            classify_output(prog, &planted),
            ProbeVerdict::Honored(_)
        ));
        assert!(classify_output(prog, &planted).into_result(prog).is_ok());

        let wrong = Output {
            stdout: b"ID  SIZE  MODIFIED  STATUS  TITLE\n".to_vec(),
            stderr: Vec::new(),
        };
        assert_eq!(classify_output(prog, &wrong), ProbeVerdict::Ignored);
        let ignored_err = ProbeVerdict::Ignored
            .into_result(prog)
            .expect_err("refused");
        assert!(
            ignored_err.contains("ignores --app_data_dir"),
            "{ignored_err}"
        );
        assert!(
            ignored_err.contains("default account only"),
            "{ignored_err}"
        );

        let empty = Output::default();
        assert_eq!(classify_output(prog, &empty), ProbeVerdict::Ignored);

        let stderr_fail = Output {
            stdout: Vec::new(),
            stderr: b"error: boom\n".to_vec(),
        };
        let unknown = classify_output(prog, &stderr_fail);
        assert!(matches!(unknown, ProbeVerdict::Unknown(_)));
        let unknown_err = unknown.into_result(prog).expect_err("refused");
        assert!(unknown_err.contains("error: boom"), "{unknown_err}");
        assert!(
            unknown_err.contains("run `/usr/local/bin/agy conversations list`"),
            "{unknown_err}"
        );

        let timeout_err = ProbeVerdict::Unanswered {
            waited: PROBE_WAIT,
            timed_out: true,
        }
        .into_result(prog)
        .expect_err("refused");
        let expected_prefix = concat!(
            "cannot check agy's per-account home: ",
            "/usr/local/bin/agy conversations list did not answer",
        );
        assert!(timeout_err.contains(expected_prefix), "{timeout_err}");
        assert!(timeout_err.contains("within 30s"), "{timeout_err}");
        assert!(
            timeout_err.contains("run `/usr/local/bin/agy conversations list`"),
            "{timeout_err}"
        );

        let spawn_err = ProbeVerdict::Unanswered {
            waited: PROBE_WAIT,
            timed_out: false,
        }
        .into_result(prog)
        .expect_err("refused");
        assert!(spawn_err.contains(expected_prefix), "{spawn_err}");
        assert!(!spawn_err.contains("within 30s"), "{spawn_err}");
        assert!(
            spawn_err.contains("run `/usr/local/bin/agy conversations list`"),
            "{spawn_err}"
        );
    }

    #[test]
    fn flight_state_rejects_corrupt_files_and_replaces_atomically() {
        let dir = Scratch::new("agy-probe-flight");
        fs::create_dir_all(&*dir).expect("mkdir");
        let files = FlightFiles::new(&dir, "testkey");
        assert_eq!(read_flight(&files.state), None);

        let first = FlightState::honored("flight-1".to_owned(), HonoredProof(()));
        write_flight(&dir, &files, &first).expect("write first flight");
        assert_eq!(read_flight(&files.state).as_ref(), Some(&first));

        #[cfg(unix)]
        {
            use std::io::Read;
            use std::os::unix::fs::MetadataExt;

            let mut old_handle = File::open(&files.state).expect("open first flight");
            let old_ino = old_handle.metadata().expect("old meta").ino();
            let second = FlightState::failed("flight-2".to_owned());
            write_flight(&dir, &files, &second).expect("write second flight");
            let new_ino = fs::metadata(&files.state).expect("new meta").ino();
            assert_ne!(
                old_ino, new_ino,
                "write_flight must replace via rename, not truncate in place"
            );

            let mut old_bytes = Vec::new();
            old_handle.read_to_end(&mut old_bytes).expect("read old fd");
            let parsed_old: FlightState =
                serde_json::from_slice(&old_bytes).expect("old fd remains intact JSON");
            assert_eq!(parsed_old, first);
            assert_eq!(read_flight(&files.state).as_ref(), Some(&second));
        }

        let leftovers: Vec<_> = fs::read_dir(&*dir)
            .expect("read dir")
            .filter_map(Result::ok)
            .filter(|entry| entry.path().extension() == Some(OsStr::new("tmp")))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");

        fs::write(&files.state, br#"{"version":1,"running":"#).expect("corrupt");
        assert_eq!(read_flight(&files.state), None);

        let wrong_version = FlightState {
            version: FLIGHT_VERSION + 1,
            ..first
        };
        let bytes = serde_json::to_vec(&wrong_version).expect("serialize");
        fs::write(&files.state, bytes).expect("write wrong version");
        assert_eq!(read_flight(&files.state), None);
    }

    #[test]
    fn process_verdicts_caches_ok_and_err_per_key_without_cross_key_leak() {
        let cache = ProcessVerdicts::new();
        let err_calls = AtomicUsize::new(0);
        for _ in 0..2 {
            let err = cache
                .get_or_verify("key-err", || {
                    err_calls.fetch_add(1, Ordering::SeqCst);
                    Err("timed out".to_owned())
                })
                .expect_err("cached err");
            assert_eq!(err, "timed out");
        }
        assert_eq!(err_calls.load(Ordering::SeqCst), 1);

        let ok_calls = AtomicUsize::new(0);
        for _ in 0..2 {
            cache
                .get_or_verify("key-ok", || {
                    ok_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
                .expect("cached ok");
        }
        assert_eq!(ok_calls.load(Ordering::SeqCst), 1);

        let other = cache.get_or_verify("key-other", || Err("other".to_owned()));
        assert_eq!(other.expect_err("distinct key"), "other");
    }

    #[test]
    fn watched_outcome_accepts_only_observed_flight_and_respects_budget() {
        let prog = OsStr::new("/usr/local/bin/agy");
        let passed = FlightState::honored("id-1".to_owned(), HonoredProof(()));
        assert_eq!(
            watched_outcome_from_state(None, &passed, prog, PROBE_WAIT),
            None
        );
        assert_eq!(
            watched_outcome_from_state(Some("id-1"), &passed, prog, PROBE_WAIT),
            Some(Ok(()))
        );

        let next_running = FlightState::started("id-2".to_owned(), Some("id-1".to_owned()));
        assert_eq!(
            watched_outcome_from_state(Some("id-1"), &next_running, prog, PROBE_WAIT),
            Some(Ok(()))
        );
        assert_eq!(
            watched_outcome_from_state(Some("id-2"), &next_running, prog, PROBE_WAIT),
            None
        );

        let short = Duration::from_millis(120);
        let long = Duration::from_secs(3);
        let short_timeout = FlightState::timed_out("id-3".to_owned(), short);
        assert_eq!(
            watched_outcome_from_state(Some("id-3"), &short_timeout, prog, long),
            None
        );
        let matched = watched_outcome_from_state(Some("id-3"), &short_timeout, prog, short);
        let err = matched
            .expect("matching timeout budget")
            .expect_err("timeout refuses");
        assert!(err.contains("did not answer within 120ms"), "{err}");
    }

    #[cfg(unix)]
    mod unix_tests {
        use std::io::Read;
        use std::process::Stdio;
        use std::sync::mpsc::{self, RecvTimeoutError, Sender};

        use crate::proc::{OwnedChild, StdioConfig};

        use super::*;

        fn read_pipe(
            mut pipe: impl Read + Send + 'static,
            is_stdout: bool,
            tx: Sender<(bool, Vec<u8>)>,
        ) {
            thread::spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    let n = pipe.read(&mut buf).unwrap_or(0);
                    if tx.send((is_stdout, buf[..n].to_vec())).is_err() || n == 0 {
                        return;
                    }
                }
            });
        }

        /// Mirrors `proc::ask` using `OwnedChild::spawn_direct` because inside `cargo test --lib`
        /// on Linux `/proc/self/exe` is the test harness rather than `harness-switch`.
        fn ask_direct(command: &Command, wait: Duration) -> Option<Output> {
            const POLL: Duration = Duration::from_millis(20);
            const DRAIN: Duration = Duration::from_secs(2);
            let stdio = StdioConfig {
                stdin: Stdio::null(),
                stdout: Stdio::piped(),
                stderr: Stdio::piped(),
            };
            let mut child = OwnedChild::spawn_direct(command, stdio, None).ok()?;
            let (tx, rx) = mpsc::channel();
            read_pipe(child.take_stdout()?, true, tx.clone());
            read_pipe(child.take_stderr()?, false, tx);
            let mut output = Output::default();
            let mut stdout_open = true;
            let mut exited = false;
            let mut deadline = Instant::now() + wait;
            loop {
                match rx.recv_timeout(POLL) {
                    Ok((true, bytes)) if bytes.is_empty() => stdout_open = false,
                    Ok((true, bytes)) => output.stdout.extend(bytes),
                    Ok((false, bytes)) => output.stderr.extend(bytes),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) if exited => return Some(output),
                    Err(RecvTimeoutError::Disconnected) => thread::sleep(POLL),
                }
                if !exited && !matches!(child.try_wait(), Ok(None)) {
                    exited = true;
                    deadline = Instant::now() + DRAIN;
                }
                if Instant::now() >= deadline {
                    if !exited {
                        child.terminate();
                    }
                    return (exited && !stdout_open).then_some(output);
                }
            }
        }

        fn verify_direct(
            program: &OsStr,
            state_dir: Option<&Path>,
            wait: Duration,
            lock_wait: Duration,
        ) -> (Result<(), String>, Vec<String>) {
            let mut notices = Vec::new();
            let result = verify_with_runner(
                program,
                state_dir,
                wait,
                lock_wait,
                ask_direct,
                |notice| notices.push(notice.to_owned()),
            );
            (result, notices)
        }

        /// Installs an executable script via a child process so the test runner never holds a
        /// write descriptor to it while sibling threads fork.
        fn install_script(path: &Path, body: &str) {
            let src = path.with_extension("src");
            fs::write(&src, body).expect("write script source");
            let mut cmd = Command::new("/bin/sh");
            cmd.args([
                "-c",
                r#"tmp="$2.$$"; cp "$1" "$tmp" && chmod 0755 "$tmp" && mv "$tmp" "$2""#,
                "sh",
            ])
            .arg(&src)
            .arg(path);
            let mut child = OwnedChild::spawn_direct(&cmd, StdioConfig::inherit(), None)
                .expect("spawn script installer");
            let status = child.wait().expect("install script");
            let _ = fs::remove_file(&src);
            assert!(status.success());
        }

        fn gated_script(dir: &Path, mode: &str, rev: &str) -> String {
            let d = dir.display();
            format!(
                r#"#!/bin/sh
# rev={rev}
set -eu
app_dir=""
case "${{1:-}}" in
  --app_data_dir=*)
    app_dir="${{1#--app_data_dir=}}"
    shift
    ;;
esac
if [ "${{1:-}}" = "conversations" ] && [ "${{2:-}}" = "list" ]; then
  printf '%s\n' "$$" >> "{d}/probes.log"
  if [ -f "{d}/gate.hold" ]; then
    : > "{d}/gate.asked"
    while [ ! -f "{d}/gate.open" ] && [ -d "{d}" ]; do
      sleep 0.02
    done
  fi
  if [ "{mode}" = "stderr_fail" ]; then
    printf 'boom: database locked\n' >&2
    exit 1
  fi
  printf 'ID  SIZE  MODIFIED  STATUS  TITLE\n'
  if [ "{mode}" = "honors" ] && [ -n "$app_dir" ]; then
    base="$HOME/.gemini"
    rel="$app_dir"
    while :; do
      case "$rel" in
        ../*) base="${{base%/*}}"; rel="${{rel#../}}" ;;
        ..) base="${{base%/*}}"; rel=""; break ;;
        *) break ;;
      esac
    done
    conv_dir="$base/$rel/conversations"
    if [ -d "$conv_dir" ]; then
      for f in "$conv_dir"/*.db; do
        [ -e "$f" ] || continue
        name="${{f##*/}}"
        printf '%s  0 B  -  idle  (untitled)\n' "${{name%.db}}"
      done
    fi
  fi
  exit 0
fi
exit 0
"#
            )
        }

        fn wait_for_file(path: &Path) {
            let started = Instant::now();
            while !path.exists() {
                assert!(
                    started.elapsed() < Duration::from_secs(5),
                    "timed out waiting for {}",
                    path.display()
                );
                thread::sleep(Duration::from_millis(10));
            }
        }

        fn probe_count(dir: &Path) -> usize {
            fs::read_to_string(dir.join("probes.log"))
                .map(|text| text.lines().count())
                .unwrap_or(0)
        }

        #[test]
        fn cold_slow_probe_fails_under_tight_wait_and_succeeds_with_longer_wait() {
            let dir = Scratch::new("agy-probe-slow-cold");
            fs::create_dir_all(&*dir).expect("mkdir");
            let state = dir.join("state");
            let agy = dir.join("agy");
            install_script(&agy, &gated_script(&dir, "honors", "v1"));

            fs::write(dir.join("gate.hold"), "").expect("hold");
            let tight = Duration::from_millis(120);
            let lock_wait = Duration::from_secs(1);
            let (res, _) = verify_direct(agy.as_os_str(), Some(&state), tight, lock_wait);
            let err = res.expect_err("tight wait must refuse");
            assert!(err.contains("did not answer within 120ms"), "{err}");
            assert!(err.contains("conversations list`"), "{err}");

            let _ = fs::remove_file(dir.join("gate.asked"));
            let _ = fs::remove_file(dir.join("gate.open"));
            let gate_dir = dir.to_path_buf();
            let releaser = thread::spawn(move || {
                wait_for_file(&gate_dir.join("gate.asked"));
                thread::sleep(Duration::from_millis(150));
                fs::write(gate_dir.join("gate.open"), "").expect("open gate");
            });
            let longer = Duration::from_secs(3);
            let (res, _) = verify_direct(agy.as_os_str(), Some(&state), longer, longer);
            res.expect("longer wait succeeds");
            releaser.join().expect("releaser");
        }

        #[test]
        fn never_answers_refuses_and_shares_timeout_with_overlapping_start() {
            let dir = Scratch::new("agy-probe-never");
            fs::create_dir_all(&*dir).expect("mkdir");
            let state = dir.join("state");
            let agy = dir.join("agy");
            install_script(&agy, &gated_script(&dir, "honors", "v1"));
            fs::write(dir.join("gate.hold"), "").expect("hold");

            let wait = Duration::from_millis(250);
            let lock_wait = Duration::from_secs(2);
            let results = thread::scope(|scope| {
                let first = scope.spawn(|| {
                    verify_direct(agy.as_os_str(), Some(&state), wait, lock_wait).0
                });
                wait_for_file(&dir.join("gate.asked"));
                let second = scope.spawn(|| {
                    verify_direct(agy.as_os_str(), Some(&state), wait, lock_wait).0
                });
                [first.join().expect("first"), second.join().expect("second")]
            });
            for res in results {
                let err = res.expect_err("hanging agy must fail");
                assert!(err.contains("did not answer within 250ms"), "{err}");
                assert!(err.contains("wait for the machine to settle"), "{err}");
            }
            assert_eq!(
                probe_count(&dir),
                1,
                "overlapping timeout should not trigger a second full hang"
            );
        }

        #[test]
        fn stderr_failure_and_corrupt_flight_are_never_treated_as_pass() {
            let dir = Scratch::new("agy-probe-corrupt");
            fs::create_dir_all(&*dir).expect("mkdir");
            let state = dir.join("state");
            fs::create_dir_all(&state).expect("mkdir state");
            let agy = dir.join("agy");
            let key = flight_key(agy.as_os_str());
            let files = FlightFiles::new(&state, &key);
            fs::write(&files.state, b"{truncated").expect("corrupt");

            let wait = Duration::from_secs(3);
            install_script(&agy, &gated_script(&dir, "stderr_fail", "v1"));
            let (res, _) = verify_direct(agy.as_os_str(), Some(&state), wait, wait);
            let err = res.expect_err("stderr failure refused");
            assert!(err.contains("boom: database locked"), "{err}");
            assert!(!err.contains("ignores --app_data_dir"), "{err}");

            install_script(&agy, &gated_script(&dir, "ignore", "v2"));
            let (res, _) = verify_direct(agy.as_os_str(), Some(&state), wait, wait);
            let err = res.expect_err("wrong folder refused");
            assert!(err.contains("ignores --app_data_dir"), "{err}");
        }

        #[test]
        fn overlapping_starts_probe_once_and_later_start_reprobes() {
            let dir = Scratch::new("agy-probe-threads");
            fs::create_dir_all(&*dir).expect("mkdir");
            let state = dir.join("state");
            let agy = dir.join("agy");
            install_script(&agy, &gated_script(&dir, "honors", "v1"));
            fs::write(dir.join("gate.hold"), "").expect("hold");

            let gate_dir = dir.to_path_buf();
            let releaser = thread::spawn(move || {
                wait_for_file(&gate_dir.join("gate.asked"));
                thread::sleep(Duration::from_millis(120));
                fs::write(gate_dir.join("gate.open"), "").expect("open gate");
            });

            let wait = Duration::from_secs(3);
            thread::scope(|scope| {
                for _ in 0..4 {
                    let agy = agy.as_os_str();
                    let state = state.as_path();
                    scope.spawn(move || {
                        let (res, notices) = verify_direct(agy, Some(state), wait, wait);
                        res.expect("concurrent start");
                        assert!(notices.is_empty(), "unexpected notices: {notices:?}");
                    });
                }
            });
            releaser.join().expect("releaser");
            assert_eq!(probe_count(&dir), 1);

            let _ = fs::remove_file(dir.join("gate.hold"));
            let (res, _) = verify_direct(agy.as_os_str(), Some(&state), wait, wait);
            res.expect("sequential start");
            assert_eq!(
                probe_count(&dir),
                2,
                "non-overlapping start must run a fresh check"
            );

            let blocked_state = dir.join("not-a-dir");
            fs::write(&blocked_state, b"file").expect("file");
            install_script(&agy, &gated_script(&dir, "ignore", "v2"));
            let (res, _) = verify_direct(agy.as_os_str(), Some(&blocked_state), wait, wait);
            let err = res.expect_err("unwritable state dir must still refuse broken agy");
            assert!(err.contains("ignores --app_data_dir"), "{err}");
        }

        #[test]
        fn different_programs_do_not_block_or_share_each_other() {
            let dir = Scratch::new("agy-probe-two-progs");
            fs::create_dir_all(&*dir).expect("mkdir");
            let state = dir.join("state");
            let dir_a = dir.join("a");
            let dir_b = dir.join("b");
            fs::create_dir_all(&dir_a).expect("mkdir a");
            fs::create_dir_all(&dir_b).expect("mkdir b");
            let agy_a = dir_a.join("agy");
            let agy_b = dir_b.join("agy");
            install_script(&agy_a, &gated_script(&dir_a, "honors", "v1"));
            install_script(&agy_b, &gated_script(&dir_b, "ignore", "v1"));
            fs::write(dir_a.join("gate.hold"), "").expect("hold a");

            let wait = Duration::from_secs(3);
            let state_a = state.clone();
            let prog_a = agy_a.clone();
            let worker = thread::spawn(move || {
                verify_direct(prog_a.as_os_str(), Some(&state_a), wait, wait).0
            });

            wait_for_file(&dir_a.join("gate.asked"));
            let (res_b, _) = verify_direct(agy_b.as_os_str(), Some(&state), wait, wait);
            let err_b = res_b.expect_err("broken program B refused while A runs");
            assert!(err_b.contains("ignores --app_data_dir"), "{err_b}");

            fs::write(dir_a.join("gate.open"), "").expect("open a");
            worker.join().expect("join a").expect("program A passes");
        }

        #[test]
        fn dead_leader_leftover_flight_does_not_block_or_pass_next_start() {
            let dir = Scratch::new("agy-probe-dead-leader");
            fs::create_dir_all(&*dir).expect("mkdir");
            let state = dir.join("state");
            let agy = dir.join("agy");
            install_script(&agy, &gated_script(&dir, "ignore", "v1"));

            let key = flight_key(agy.as_os_str());
            let files = FlightFiles::new(&state, &key);
            let dead = FlightState::started("dead-leader".to_owned(), None);
            write_flight(&state, &files, &dead).expect("write dead flight");

            let wait = Duration::from_secs(3);
            let (res, _) = verify_direct(agy.as_os_str(), Some(&state), wait, wait);
            let err = res.expect_err("dead leader state must not pass broken agy");
            assert!(err.contains("ignores --app_data_dir"), "{err}");
            assert_eq!(probe_count(&dir), 1);

            install_script(&agy, &gated_script(&dir, "honors", "v2"));
            let (res, _) = verify_direct(agy.as_os_str(), Some(&state), wait, wait);
            res.expect("healthy agy passes after dead leader");
            assert_eq!(probe_count(&dir), 2);
        }

        #[test]
        fn suspended_lock_holder_falls_back_after_bounded_wait_with_notice() {
            let dir = Scratch::new("agy-probe-stalled-lock");
            fs::create_dir_all(&*dir).expect("mkdir");
            let state = dir.join("state");
            let agy = dir.join("agy");
            install_script(&agy, &gated_script(&dir, "honors", "v1"));

            let key = flight_key(agy.as_os_str());
            let files = FlightFiles::new(&state, &key);
            let holder = open_lock_file(&state, &files.lock).expect("open lock");
            holder.lock().expect("hold probe lock");

            let wait = Duration::from_secs(3);
            let lock_wait = Duration::from_millis(150);
            let (res, notices) = verify_direct(agy.as_os_str(), Some(&state), wait, lock_wait);
            res.expect("direct fallback probe should succeed");
            assert_eq!(probe_count(&dir), 1);
            assert_eq!(notices.len(), 1, "notices: {notices:?}");
            assert!(
                notices[0].contains("did not finish within 150ms; running a check directly"),
                "{}",
                notices[0]
            );

            install_script(&agy, &gated_script(&dir, "ignore", "v2"));
            let (res, notices) = verify_direct(agy.as_os_str(), Some(&state), wait, lock_wait);
            let err = res.expect_err("direct fallback must still refuse broken agy");
            assert!(err.contains("ignores --app_data_dir"), "{err}");
            assert_eq!(notices.len(), 1);
            drop(holder);
        }
    }
}
