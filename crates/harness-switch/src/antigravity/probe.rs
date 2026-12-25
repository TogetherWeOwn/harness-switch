//! Verifies that the configured `agy` binary honors `--app_data_dir` and caches passing verdicts
//! per exact binary identity so busy machines do not re-run the probe on every start.

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::paths::Paths;
use crate::proc::{self, Output};

const PROBE_CONVERSATION: &str = "00000000-0000-4000-8000-00000000a9e0";
const PROBE_WAIT: Duration = Duration::from_secs(30);
const FULL_HASH_MAX_LEN: u64 = 64 * 1024;
const SAMPLE_BYTES: usize = 4096;
#[cfg(unix)]
const MAX_SHIM_TARGETS: usize = 32;
const VERDICT_VERSION: u32 = 1;
const VERDICT_FILE: &str = "antigravity-probe.json";
const LOCK_FILE: &str = "antigravity-probe.lock";

static PROBE_LOCK: Mutex<()> = Mutex::new(());
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HonoredProof(());

/// Outcome of probing `agy conversations list`. Only [`ProbeVerdict::Honored`] permits starting
/// an added account or writing a saved verdict.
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FileStamp {
    path: String,
    len: u64,
    modified_sec: i64,
    modified_nsec: u32,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime_sec: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
    sample_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct BinaryIdentity {
    resolved: String,
    binary: FileStamp,
    shim_targets: Vec<FileStamp>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SavedVerdict {
    version: u32,
    identity: BinaryIdentity,
}

pub(crate) fn override_still_works(program: &OsStr) -> Result<(), String> {
    let state_dir = Paths::from_env().ok().map(|paths| paths.state_dir);
    verify_with_store(program, state_dir.as_deref(), PROBE_WAIT)
}

pub(crate) fn verify_with_store(
    program: &OsStr,
    state_dir: Option<&Path>,
    wait: Duration,
) -> Result<(), String> {
    verify_with_runner(program, state_dir, wait, |cmd, wait| {
        proc::ask(cmd, "", wait, |_| true)
    })
}

fn verify_with_runner(
    program: &OsStr,
    state_dir: Option<&Path>,
    wait: Duration,
    mut run_probe: impl FnMut(&Command, Duration) -> Option<Output>,
) -> Result<(), String> {
    if let Some(dir) = state_dir
        && let Some(identity) = BinaryIdentity::of(program)
        && load_matching_verdict(dir, &identity)
    {
        return Ok(());
    }

    let _in_proc = PROBE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let _file_lock = state_dir.and_then(|dir| lock_probe(dir).ok());

    if let Some(dir) = state_dir
        && let Some(identity) = BinaryIdentity::of(program)
        && load_matching_verdict(dir, &identity)
    {
        return Ok(());
    }

    for attempt in 0..2 {
        let before = BinaryIdentity::of(program);
        let proof = probe_once(program, wait, &mut run_probe).into_result(program)?;
        let after = BinaryIdentity::of(program);
        match (before, after) {
            (Some(before), Some(after)) if before == after => {
                if let Some(dir) = state_dir {
                    let _ = save_verdict(dir, &after, proof);
                }
                return Ok(());
            }
            (None, None) => return Ok(()),
            _ if attempt == 0 => continue,
            _ => {
                let reason = format!(
                    "{} changed during the per-account home check",
                    Path::new(program).display()
                );
                let verdict = ProbeVerdict::Unknown(reason);
                return verdict.into_result(program).map(|_| ());
            }
        }
    }
    unreachable!("two attempts always return")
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

fn lock_probe(state_dir: &Path) -> io::Result<File> {
    fs::create_dir_all(state_dir)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(state_dir.join(LOCK_FILE))?;
    file.lock()?;
    Ok(file)
}

fn load_matching_verdict(state_dir: &Path, expected: &BinaryIdentity) -> bool {
    let Ok(bytes) = fs::read(state_dir.join(VERDICT_FILE)) else {
        return false;
    };
    let Ok(saved) = serde_json::from_slice::<SavedVerdict>(&bytes) else {
        return false;
    };
    saved.version == VERDICT_VERSION && saved.identity == *expected
}

fn save_verdict(
    state_dir: &Path,
    identity: &BinaryIdentity,
    _proof: HonoredProof,
) -> io::Result<()> {
    fs::create_dir_all(state_dir)?;
    let target = state_dir.join(VERDICT_FILE);
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp = state_dir.join(format!("{VERDICT_FILE}.{}.{n}.tmp", std::process::id()));
    let verdict = SavedVerdict {
        version: VERDICT_VERSION,
        identity: identity.clone(),
    };
    let bytes = serde_json::to_vec(&verdict).map_err(io::Error::other)?;
    fs::write(&temp, bytes)?;
    fs::rename(&temp, &target).inspect_err(|_| {
        let _ = fs::remove_file(&temp);
    })
}

impl BinaryIdentity {
    fn of(program: &OsStr) -> Option<Self> {
        let resolved_path = resolve_program(program)?;
        let resolved = resolved_path.to_str()?.to_owned();
        let canonical = fs::canonicalize(&resolved_path).ok()?;
        let (binary, small_bytes) = FileStamp::read(&canonical)?;
        let shim_targets = match small_bytes.as_deref() {
            Some(bytes) if bytes.starts_with(b"#!") => {
                shim_targets(resolved_path.file_name(), &canonical, bytes)?
            }
            _ => Vec::new(),
        };
        Some(Self {
            resolved,
            binary,
            shim_targets,
        })
    }
}

impl FileStamp {
    fn read(canonical: &Path) -> Option<(Self, Option<Vec<u8>>)> {
        let meta = fs::metadata(canonical).ok()?;
        if !meta.is_file() {
            return None;
        }
        let path = canonical.to_str()?.to_owned();
        let len = meta.len();
        let (modified_sec, modified_nsec) = system_time_parts(meta.modified().ok()?)?;
        let (sample_hash, small_bytes) = file_sample_hash(canonical, len).ok()?;
        #[cfg(unix)]
        let stamp = {
            use std::os::unix::fs::MetadataExt;
            Self {
                path,
                len,
                modified_sec,
                modified_nsec,
                dev: meta.dev(),
                ino: meta.ino(),
                ctime_sec: meta.ctime(),
                ctime_nsec: meta.ctime_nsec(),
                sample_hash,
            }
        };
        #[cfg(not(unix))]
        let stamp = Self {
            path,
            len,
            modified_sec,
            modified_nsec,
            sample_hash,
        };
        Some((stamp, small_bytes))
    }
}

fn resolve_program(program: &OsStr) -> Option<PathBuf> {
    let path = Path::new(program);
    if path.components().count() > 1 {
        return is_executable_path(path).then(|| path.to_path_buf());
    }
    let mut named = program.to_owned();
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

#[cfg(unix)]
fn is_shell_sep(c: char) -> bool {
    const SEPS: &[char] = &['"', '\'', ';', '&', '|', '(', ')', '=', '`', '<', '>'];
    c.is_ascii_whitespace() || SEPS.contains(&c)
}

/// Real `agy` installs may be wrapped in a `#!` shim that execs another binary by path or `PATH`.
/// Stamping those targets prevents a saved verdict from surviving an update to the real binary.
#[cfg(unix)]
fn shim_targets(
    program_name: Option<&OsStr>,
    primary: &Path,
    script: &[u8],
) -> Option<Vec<FileStamp>> {
    let text = std::str::from_utf8(script).ok()?;
    let mut candidates = Vec::new();
    let mut push_file = |path: &Path| {
        if let Ok(canonical) = fs::canonicalize(path)
            && canonical != primary
            && is_executable_path(&canonical)
            && !candidates.contains(&canonical)
        {
            candidates.push(canonical);
        }
    };

    if let Some(shebang) = text.lines().next().and_then(|line| line.strip_prefix("#!"))
        && let Some(interp) = shebang.split_whitespace().next()
    {
        push_file(Path::new(interp));
    }

    for token in text.split(is_shell_sep) {
        if token.starts_with('/') {
            push_file(Path::new(token));
        }
    }

    if let (Some(name), Some(path_env)) = (program_name, std::env::var_os("PATH")) {
        for dir in std::env::split_paths(&path_env) {
            let candidate = dir.join(name);
            if is_executable_path(&candidate) {
                push_file(&candidate);
            }
        }
    }

    if candidates.len() > MAX_SHIM_TARGETS {
        return None;
    }

    let mut stamps = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        stamps.push(FileStamp::read(&candidate)?.0);
    }
    Some(stamps)
}

#[cfg(not(unix))]
fn shim_targets(_: Option<&OsStr>, _: &Path, _: &[u8]) -> Option<Vec<FileStamp>> {
    Some(Vec::new())
}

fn system_time_parts(time: SystemTime) -> Option<(i64, u32)> {
    match time.duration_since(UNIX_EPOCH) {
        Ok(d) => Some((i64::try_from(d.as_secs()).ok()?, d.subsec_nanos())),
        Err(err) => {
            let d = err.duration();
            let secs = i64::try_from(d.as_secs()).ok()?;
            Some((secs.checked_neg()?, d.subsec_nanos()))
        }
    }
}

/// Hashes small files in full and samples the first and last 4 KiB of large binaries so checking
/// a ~360 MB `agy` executable stays sub-millisecond while still detecting in-place overwrites.
fn file_sample_hash(path: &Path, len: u64) -> io::Result<(String, Option<Vec<u8>>)> {
    const FNV_OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    let mut file = File::open(path)?;
    if len <= FULL_HASH_MAX_LEN {
        let mut buf = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
        file.take(FULL_HASH_MAX_LEN + 1).read_to_end(&mut buf)?;
        if u64::try_from(buf.len()).ok() != Some(len) {
            return Err(io::Error::other("file size changed during read"));
        }
        let hash = fnv1a_128(FNV_OFFSET, &buf);
        return Ok((format!("{hash:032x}"), Some(buf)));
    }
    let mut head = [0u8; SAMPLE_BYTES];
    file.read_exact(&mut head)?;
    let mut tail = [0u8; SAMPLE_BYTES];
    file.seek(SeekFrom::Start(len - SAMPLE_BYTES as u64))?;
    file.read_exact(&mut tail)?;
    let hash = fnv1a_128(fnv1a_128(FNV_OFFSET, &head), &tail);
    Ok((format!("{hash:032x}"), None))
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
    use super::*;
    use crate::scratch::Scratch;

    #[test]
    fn verdict_distinguishes_all_outcomes_and_names_next_steps() {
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
            waited: Duration::from_secs(30),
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
            waited: Duration::from_secs(30),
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
    fn saved_verdict_rejects_corrupt_truncated_or_mismatched_files() {
        let dir = Scratch::new("agy-probe-saved");
        fs::create_dir_all(&*dir).expect("mkdir");
        let bin = dir.join("fake-agy");
        fs::write(&bin, b"binary-v1").expect("write bin");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::Permissions::from_mode(0o755);
            fs::set_permissions(&bin, mode).expect("chmod");
        }

        let id_v1 = BinaryIdentity::of(bin.as_os_str()).expect("identity v1");
        assert!(!load_matching_verdict(&dir, &id_v1));

        save_verdict(&dir, &id_v1, HonoredProof(())).expect("save verdict");
        assert!(load_matching_verdict(&dir, &id_v1));

        fs::write(&bin, b"binary-v2").expect("overwrite bin");
        let id_v2 = BinaryIdentity::of(bin.as_os_str()).expect("identity v2");
        assert_ne!(id_v1, id_v2);
        assert!(!load_matching_verdict(&dir, &id_v2));

        let verdict_path = dir.join(VERDICT_FILE);
        fs::write(&verdict_path, br#"{"version":1,"identity":{"#).expect("corrupt");
        assert!(!load_matching_verdict(&dir, &id_v1));

        let wrong_version = serde_json::to_vec(&SavedVerdict {
            version: VERDICT_VERSION + 1,
            identity: id_v1.clone(),
        })
        .expect("serialize");
        fs::write(&verdict_path, wrong_version).expect("write wrong version");
        assert!(!load_matching_verdict(&dir, &id_v1));
    }

    #[cfg(unix)]
    mod unix_tests {
        use std::process::Stdio;
        use std::sync::mpsc::{self, RecvTimeoutError, Sender};
        use std::thread;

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
        ) -> Result<(), String> {
            verify_with_runner(program, state_dir, wait, ask_direct)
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
            let err = verify_direct(agy.as_os_str(), Some(&state), tight)
                .expect_err("tight wait must refuse");
            assert!(err.contains("did not answer within 120ms"), "{err}");
            assert!(err.contains("conversations list`"), "{err}");
            assert!(!state.join(VERDICT_FILE).exists());

            let _ = fs::remove_file(dir.join("gate.asked"));
            let _ = fs::remove_file(dir.join("gate.open"));
            let gate_dir = dir.to_path_buf();
            let releaser = thread::spawn(move || {
                wait_for_file(&gate_dir.join("gate.asked"));
                thread::sleep(Duration::from_millis(150));
                fs::write(gate_dir.join("gate.open"), "").expect("open gate");
            });
            let longer = Duration::from_secs(3);
            let result = verify_direct(agy.as_os_str(), Some(&state), longer);
            result.expect("longer wait succeeds");
            releaser.join().expect("releaser");
            assert!(state.join(VERDICT_FILE).exists());
        }

        #[test]
        fn never_answers_refuses_and_writes_no_verdict() {
            let dir = Scratch::new("agy-probe-never");
            fs::create_dir_all(&*dir).expect("mkdir");
            let state = dir.join("state");
            let agy = dir.join("agy");
            install_script(&agy, &gated_script(&dir, "honors", "v1"));
            fs::write(dir.join("gate.hold"), "").expect("hold");

            let wait = Duration::from_millis(150);
            let err = verify_direct(agy.as_os_str(), Some(&state), wait)
                .expect_err("hanging agy must fail");
            assert!(err.contains("did not answer within 150ms"), "{err}");
            assert!(err.contains("wait for the machine to settle"), "{err}");
            assert!(!state.join(VERDICT_FILE).exists());
        }

        #[test]
        fn stderr_failure_and_corrupt_verdict_are_never_treated_as_pass() {
            let dir = Scratch::new("agy-probe-corrupt");
            fs::create_dir_all(&*dir).expect("mkdir");
            let state = dir.join("state");
            fs::create_dir_all(&state).expect("mkdir state");
            fs::write(state.join(VERDICT_FILE), b"{truncated").expect("corrupt");

            let agy = dir.join("agy");
            let wait = Duration::from_secs(3);
            install_script(&agy, &gated_script(&dir, "stderr_fail", "v1"));
            let err = verify_direct(agy.as_os_str(), Some(&state), wait)
                .expect_err("stderr failure refused");
            assert!(err.contains("boom: database locked"), "{err}");
            assert!(!err.contains("ignores --app_data_dir"), "{err}");

            install_script(&agy, &gated_script(&dir, "ignore", "v2"));
            let err = verify_direct(agy.as_os_str(), Some(&state), wait)
                .expect_err("wrong folder refused");
            assert!(err.contains("ignores --app_data_dir"), "{err}");
        }

        #[test]
        fn binary_replaced_while_probe_runs_is_reprobed_and_never_saved_for_old_binary() {
            let dir = Scratch::new("agy-probe-mid-swap");
            fs::create_dir_all(&*dir).expect("mkdir");
            let state = dir.join("state");
            let agy = dir.join("agy");
            install_script(&agy, &gated_script(&dir, "honors", "v1"));
            fs::write(dir.join("gate.hold"), "").expect("hold");

            let swap_dir = dir.to_path_buf();
            let swap_agy = agy.clone();
            let swapper = thread::spawn(move || {
                wait_for_file(&swap_dir.join("gate.asked"));
                install_script(&swap_agy, &gated_script(&swap_dir, "ignore", "v2"));
                let _ = fs::remove_file(swap_dir.join("gate.hold"));
                fs::write(swap_dir.join("gate.open"), "").expect("open gate");
            });

            let wait = Duration::from_secs(3);
            let err = verify_direct(agy.as_os_str(), Some(&state), wait)
                .expect_err("swapped broken binary must be refused");
            swapper.join().expect("swapper");
            assert!(err.contains("ignores --app_data_dir"), "{err}");
            assert_eq!(probe_count(&dir), 2);
            assert!(!state.join(VERDICT_FILE).exists());
        }

        #[test]
        fn concurrent_threads_probe_once_and_unwritable_state_dir_still_enforces_probe() {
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
                        let result = verify_direct(agy, Some(state), wait);
                        result.expect("concurrent start");
                    });
                }
            });
            releaser.join().expect("releaser");
            assert_eq!(probe_count(&dir), 1);

            let blocked_state = dir.join("not-a-dir");
            fs::write(&blocked_state, b"file").expect("file");
            install_script(&agy, &gated_script(&dir, "ignore", "v2"));
            let _ = fs::remove_file(dir.join("gate.hold"));
            let err = verify_direct(agy.as_os_str(), Some(&blocked_state), wait)
                .expect_err("unwritable state dir must still refuse broken agy");
            assert!(err.contains("ignores --app_data_dir"), "{err}");
        }

        #[test]
        fn shim_identity_tracks_executable_targets_and_ignores_non_executable_files() {
            let dir = Scratch::new("agy-probe-shim-id");
            fs::create_dir_all(&*dir).expect("mkdir");
            let target = dir.join("real-agy");
            let log = dir.join("probe.log");
            let shim = dir.join("agy");
            install_script(&target, "#!/bin/sh\necho v1\n");
            let body = format!(
                "#!/bin/sh\necho hi >> '{}'\nexec '{}' \"$@\"\n",
                log.display(),
                target.display()
            );
            install_script(&shim, &body);

            let before = BinaryIdentity::of(shim.as_os_str()).expect("before");
            fs::write(&log, b"entry 1\n").expect("write log");
            let after_log = BinaryIdentity::of(shim.as_os_str()).expect("after log");
            assert_eq!(before, after_log);

            install_script(&target, "#!/bin/sh\necho v2\n");
            let after_target = BinaryIdentity::of(shim.as_os_str()).expect("after target");
            assert_ne!(before, after_target);
        }

        #[test]
        fn suspended_lock_holder_does_not_block_start_forever() {
            let dir = Scratch::new("agy-probe-stalled-lock");
            fs::create_dir_all(&*dir).expect("mkdir");
            let state = dir.join("state");
            let agy = dir.join("agy");
            install_script(&agy, &gated_script(&dir, "honors", "v1"));

            let holder = lock_probe(&state).expect("hold probe lock");
            let (tx, rx) = mpsc::channel();
            let prog = agy.clone();
            let state_copy = state.clone();
            let worker = thread::spawn(move || {
                let wait = Duration::from_secs(3);
                let res = verify_direct(prog.as_os_str(), Some(&state_copy), wait);
                let _ = tx.send(res);
            });

            let received = rx.recv_timeout(Duration::from_secs(2));
            drop(holder);
            worker.join().expect("join probe worker");
            let result = received.expect("start waited without limit on a held probe lock");
            result.expect("direct fallback probe should succeed");
        }
    }
}
