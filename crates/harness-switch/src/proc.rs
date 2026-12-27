//! Single-owner child-process handling across Linux, macOS, and Windows.
//!
//! Every child process runs behind [`OwnedChild`]. Raw process IDs never escape this module,
//! and callers cannot invoke `Child::kill`, `Child::wait`, or `kill(2)` directly.
//!
//! - **Linux:** Installs a `SIGCHLD` handler before spawning, binds every child to the wrapper
//!   with `PR_SET_PDEATHSIG(SIGKILL)`, opens a kernel `pidfd` before any reap can occur, and
//!   sends every signal through `pidfd_send_signal`. If `pidfd_open` fails with `ENOSYS`,
//!   `EMFILE`, or `ENFILE`, it falls back to the mutex-locked single-owner handle.
//! - **macOS:** Installs a `SIGCHLD` handler before spawning and guards every signal and reap
//!   with one owner lock so the wrapper never signals a reused PID. Observed runs additionally
//!   attach a `/bin/sh` [`StandIn`] watcher inside [`OwnedChild`] so the watcher always lets go
//!   before reaping.
//! - **Windows:** Wraps `std::process::Child`, which owns a Win32 kernel process handle; no raw
//!   PID is ever signalled.

use std::io::{self, Read, Write};
use std::process::{ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

/// The exit code for a CLI that cannot be started, as in a shell.
pub const NOT_STARTED: i32 = 127;

/// Standard I/O streams applied to a child command after platform death-binding setup.
pub struct StdioConfig {
    pub stdin: Stdio,
    pub stdout: Stdio,
    pub stderr: Stdio,
}

impl StdioConfig {
    pub fn inherit() -> Self {
        Self {
            stdin: Stdio::inherit(),
            stdout: Stdio::inherit(),
            stderr: Stdio::inherit(),
        }
    }

    pub fn piped_inout() -> Self {
        Self {
            stdin: Stdio::piped(),
            stdout: Stdio::piped(),
            stderr: Stdio::inherit(),
        }
    }
}

/// Exit code to report for a child that ended: its own code, or 128 plus the signal that killed it.
pub fn exit_code(status: ExitStatus) -> i32 {
    imp::exit_code(status)
}

/// The write end of a child's stdin, for one thread that writes. `write` takes what fits now and never waits for the
/// child; `wait_for_room` waits a moment. Dropping it closes the child's stdin.
pub use imp::Input;

/// Single owner of a running or ended child process. Holds the private `std::process::Child`, its
/// platform signalling capability, and any macOS `StandIn` watcher. Dropping an unwaited child
/// disarms signal forwarding, stops the child, releases any watcher, and reaps it.
pub struct OwnedChild(imp::OwnedChild);

impl OwnedChild {
    /// Spawns `command` with the wrapper's environment (plus `command`'s overrides), attached to
    /// the wrapper's death binding on Linux and guarded against `SIGCHLD = SIG_IGN` on Unix.
    pub fn spawn(command: &Command, stdio: StdioConfig) -> io::Result<Self> {
        imp::OwnedChild::spawn(command, stdio, false, None).map(Self)
    }

    /// Like [`Self::spawn`], clearing the inherited environment before applying `command`'s own
    /// `env` entries.
    pub fn spawn_isolated(command: &Command, stdio: StdioConfig) -> io::Result<Self> {
        imp::OwnedChild::spawn(command, stdio, true, None).map(Self)
    }

    /// Spawns `command` and attaches its signalling capability to `forwarder`.
    pub fn spawn_forwarded(
        command: &Command,
        stdio: StdioConfig,
        forwarder: &SignalForwarder,
    ) -> io::Result<Self> {
        imp::OwnedChild::spawn(command, stdio, false, Some(&forwarder.0)).map(Self)
    }

    /// Spawns `command` without re-execing `/proc/self/exe` (for unit tests inside `cargo test`,
    /// where `/proc/self/exe` is the test runner rather than `harness-switch`).
    #[cfg(test)]
    pub(crate) fn spawn_direct(
        command: &Command,
        stdio: StdioConfig,
        forwarder: Option<&SignalForwarder>,
    ) -> io::Result<Self> {
        imp::OwnedChild::spawn_direct(command, stdio, forwarder.map(|f| &f.0)).map(Self)
    }

    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.0.take_stdin()
    }

    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.0.take_stdout()
    }

    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.0.take_stderr()
    }

    /// Checks whether the child has exited. If it reaps the child, the signalling target is
    /// cleared atomically under the owner lock and the status is cached for later calls.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.0.try_wait()
    }

    /// Stops the child and reaps it. Idempotent once the child has been reaped.
    /// Unix asks first with `SIGTERM` and kills after three seconds; Windows kills at once.
    pub fn terminate(&mut self) {
        self.0.terminate();
    }

    /// Waits for the child to end with forwarded signals active, disarms forwarding and any
    /// watcher before reaping, then reaps the child and returns its exit status. Idempotent.
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        self.0.wait()
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn uses_pidfd(&self) -> bool {
        self.0.uses_pidfd()
    }
}

/// Forwards termination signals to whichever [`OwnedChild`] is currently attached. Installs the
/// `SIGCHLD` handler before the first child starts. A no-op on Windows, where the child shares
/// our console group.
pub struct SignalForwarder(imp::SignalForwarder);

impl SignalForwarder {
    pub fn start() -> Self {
        Self(imp::SignalForwarder::start_standard())
    }

    pub fn signalled(&self) -> Arc<AtomicBool> {
        self.0.signalled()
    }

    #[cfg(all(test, unix))]
    pub(crate) fn has_target(&self) -> bool {
        self.0.has_target()
    }
}

/// Stands in for a CLI that the caller takes this process for: what ends one of the two ends the
/// other the same way. `start` comes before the CLI, so a failure leaves the choice to run it
/// some other way.
pub struct StandIn(imp::StandIn);

impl StandIn {
    pub fn start() -> io::Result<Self> {
        imp::StandIn::start().map(Self)
    }

    /// Spawns `cli` bound to this stand-in and attached to `forwarder`. Any watcher lives inside
    /// the returned [`OwnedChild`] and is guaranteed to let go before the child is reaped.
    pub fn spawn(
        self,
        cli: &Command,
        stdio: StdioConfig,
        forwarder: &SignalForwarder,
    ) -> io::Result<OwnedChild> {
        self.0.spawn(cli, stdio, &forwarder.0).map(OwnedChild)
    }
}

#[derive(Default)]
pub struct Output {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Runs `command` with no stdin and returns its stdout, or `None` when it cannot start, fails to
/// finish within `wait` (it is stopped then), or leaves its stdout open after it exits.
pub fn stdout_within(command: &Command, wait: Duration) -> Option<Vec<u8>> {
    ask(command, "", wait, |_| true).map(|output| output.stdout)
}

/// As [`stdout_within`], with stderr too, for a command that gets `stdin`. That one can end when
/// its stdin closes, before it has answered, so its stdin stays open until the output is
/// `answered`. It is stopped then.
pub fn ask(
    command: &Command,
    stdin: &str,
    wait: Duration,
    answered: impl Fn(&Output) -> bool,
) -> Option<Output> {
    const POLL: Duration = Duration::from_millis(20);
    const DRAIN: Duration = Duration::from_secs(2);
    let asks = !stdin.is_empty();
    let stdio = StdioConfig {
        stdin: if asks { Stdio::piped() } else { Stdio::null() },
        stdout: Stdio::piped(),
        stderr: Stdio::piped(),
    };
    let mut child = OwnedChild::spawn(command, stdio).ok()?;
    let mut input = child.take_stdin();
    if let Some(input) = &mut input {
        // A child that ended already has said why.
        let _ = input.write_all(stdin.as_bytes());
    }
    let (tx, pieces) = mpsc::channel();
    read_into(child.take_stdout()?, tx.clone(), Piece::Stdout);
    read_into(child.take_stderr()?, tx, Piece::Stderr);
    let mut output = Output::default();
    let mut stdout_open = true;
    let mut exited = false;
    let mut deadline = Instant::now() + wait;
    loop {
        match pieces.recv_timeout(POLL) {
            Ok(Piece::Stdout(bytes)) if bytes.is_empty() => stdout_open = false,
            Ok(Piece::Stdout(bytes)) => output.stdout.extend(bytes),
            Ok(Piece::Stderr(bytes)) => output.stderr.extend(bytes),
            Err(RecvTimeoutError::Timeout) => {}
            // Both are closed.
            Err(RecvTimeoutError::Disconnected) if exited => return Some(output),
            Err(RecvTimeoutError::Disconnected) => std::thread::sleep(POLL),
        }
        if asks && answered(&output) {
            drop(input);
            child.terminate();
            return Some(output);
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

enum Piece {
    /// Empty at its end.
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
}

fn read_into(
    mut pipe: impl Read + Send + 'static,
    pieces: Sender<Piece>,
    piece: fn(Vec<u8>) -> Piece,
) {
    std::thread::spawn(move || {
        let mut buffer = [0; 8192];
        loop {
            let read = pipe.read(&mut buffer).unwrap_or(0);
            if pieces.send(piece(buffer[..read].to_vec())).is_err() || read == 0 {
                return;
            }
        }
    });
}

/// Runs a child with inherited stdio and waits for it to exit. On Unix a signal that would end us, as Ctrl-C does, ends only
/// the child, so the caller can still act on how it ended.
pub fn run_status(command: &Command) -> io::Result<ExitStatus> {
    let forwarder = SignalForwarder::start();
    let mut child = OwnedChild::spawn_forwarded(command, StdioConfig::inherit(), &forwarder)?;
    child.wait()
}

/// Runs a child that has our stdio, as if it had taken our place: it gets each signal that comes to
/// us once, and we stop when it does and only while it is stopped. What goes to our whole process
/// group, as Ctrl-C does, the child has already. Calls `started` once the child runs. No program can
/// catch a SIGKILL or SIGSTOP. On Linux the child ends with us after such a SIGKILL and stops after
/// such a SIGSTOP. Elsewhere one for us alone stays with us.
pub fn run_in_foreground(command: &Command, started: impl FnOnce()) -> io::Result<ExitStatus> {
    imp::run_in_foreground(command, started)
}

/// The only argument, name included, of a process that [`run_in_foreground`] starts of this program.
pub const WITNESS: &str = "signal-witness";

/// What this program does as that process.
pub fn witness() -> i32 {
    imp::witness()
}

/// Ends this process by the signal that ended the CLI, or returns the exit code to use.
pub fn end_as(cli: ExitStatus) -> i32 {
    imp::end_as(cli)
}

/// The first argument of a start that is to become a CLI. Only `OwnedChild` and `StandIn` start one.
#[cfg(unix)]
pub const BECOME: &str = "__become";
#[cfg(unix)]
pub use imp::try_become_cli;

#[cfg(any(test, not(target_os = "linux")))]
fn copy_command(cli: &Command, clear_env: bool) -> Command {
    let mut command = Command::new(cli.get_program());
    command.args(cli.get_args());
    if clear_env {
        command.env_clear();
    }
    if let Some(dir) = cli.get_current_dir() {
        command.current_dir(dir);
    }
    for (name, value) in cli.get_envs() {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    command
}

fn apply_stdio(command: &mut Command, stdio: StdioConfig) {
    command
        .stdin(stdio.stdin)
        .stdout(stdio.stdout)
        .stderr(stdio.stderr);
}

#[cfg(unix)]
mod imp {
    use std::ffi::{OsStr, OsString};
    use std::fs::{File, OpenOptions};
    use std::io::{self, PipeReader, Read, Write};
    use std::os::fd::{AsFd, AsRawFd, RawFd};
    #[cfg(target_os = "linux")]
    use std::os::fd::{BorrowedFd, OwnedFd};
    #[cfg(target_os = "linux")]
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::process::{CommandExt, ExitStatusExt, parent_id};
    use std::path::{Path, PathBuf};
    use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, PoisonError};
    #[cfg(not(target_os = "linux"))]
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use nix::errno::Errno;
    use nix::fcntl::{FcntlArg, FdFlag, OFlag, fcntl};
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    use nix::sys::pthread::{pthread_kill, pthread_self};
    use nix::sys::signal::{SigSet, SigmaskHow, Signal, kill};
    use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
    #[cfg(target_os = "linux")]
    use nix::unistd::pipe2;
    use nix::unistd::{Pid, close};

    #[cfg(any(test, not(target_os = "linux")))]
    use super::copy_command;
    use super::{BECOME, NOT_STARTED, StdioConfig, apply_stdio};

    const GRACE: Duration = Duration::from_secs(3);
    const POLL: Duration = Duration::from_millis(20);
    /// In milliseconds. A witness that takes longer is stuck.
    const ANSWER: u16 = 1_000;
    const FORWARDED: [Signal; 4] = [
        Signal::SIGINT,
        Signal::SIGTERM,
        Signal::SIGHUP,
        Signal::SIGQUIT,
    ];
    /// What a CLI in our place would get besides.
    const OTHERS: [Signal; 2] = [Signal::SIGUSR1, Signal::SIGUSR2];
    /// What a terminal stops a group with: on Ctrl-Z, and when a background group reads or writes
    /// there.
    const STOPS: [Signal; 3] = [Signal::SIGTSTP, Signal::SIGTTIN, Signal::SIGTTOU];

    static SIGCHLD_KEPT: Mutex<bool> = Mutex::new(false);
    /// Serializes `Command::spawn` while a helper descriptor has `FD_CLOEXEC` temporarily cleared
    /// so no sibling spawn can inherit it.
    static SPAWN_LOCK: Mutex<()> = Mutex::new(());

    pub fn exit_code(status: ExitStatus) -> i32 {
        status
            .code()
            .or_else(|| status.signal().map(|signal| 128 + signal))
            .unwrap_or(1)
    }

    /// With `SIGCHLD` ignored, which a caller can pass on, the system reaps each child as it ends:
    /// its pid is free at once and its status lost. Any handler ends that.
    fn keep_ended_children() -> io::Result<()> {
        let mut kept = SIGCHLD_KEPT.lock().unwrap_or_else(PoisonError::into_inner);
        if *kept {
            return Ok(());
        }
        signal_hook::flag::register(Signal::SIGCHLD as i32, Arc::default())?;
        *kept = true;
        Ok(())
    }

    /// Whether each of these signals has come.
    type Came = Vec<(Signal, Arc<AtomicBool>)>;

    /// From here on these signals only set their flags.
    fn watch(signals: impl IntoIterator<Item = Signal>) -> Came {
        signals
            .into_iter()
            .filter_map(|signal| {
                let flag = Arc::new(AtomicBool::new(false));
                signal_hook::flag::register(signal as i32, Arc::clone(&flag)).ok()?;
                Some((signal, flag))
            })
            .collect()
    }

    #[allow(clippy::disallowed_methods)]
    fn send_raw_under_lock(pid: Pid, signal: Signal) {
        let _ = kill(pid, signal);
    }

    #[derive(Clone)]
    pub(super) enum SignalHandle {
        #[cfg(target_os = "linux")]
        PidFd(Arc<OwnedFd>),
        LockedPid(Arc<Mutex<Option<Pid>>>),
        #[cfg(target_os = "linux")]
        Disarmed,
    }

    impl SignalHandle {
        #[allow(clippy::disallowed_methods)]
        fn open(child: &Child) -> Self {
            Self::of(child.id())
        }

        /// Of a process that keeps its pid until this returns.
        fn of(pid: u32) -> Self {
            let raw = i32::try_from(pid).ok();
            #[cfg(target_os = "linux")]
            {
                let Some(raw) = raw else {
                    return Self::Disarmed;
                };
                let Some(rustix_pid) = rustix::process::Pid::from_raw(raw) else {
                    return Self::Disarmed;
                };
                match rustix::process::pidfd_open(rustix_pid, rustix::process::PidfdFlags::empty())
                {
                    Ok(fd) => Self::PidFd(Arc::new(fd)),
                    // ESRCH means the child is already gone; refuse to arm a raw PID.
                    Err(err) if err == rustix::io::Errno::SRCH => Self::Disarmed,
                    // Kernel < 5.3 (ENOSYS) or fd pressure (EMFILE/ENFILE): keep_ended_children()
                    // already ran before spawn, so the single-owner locked PID is still race-free.
                    Err(_) => Self::LockedPid(Arc::new(Mutex::new(Some(Pid::from_raw(raw))))),
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                let pid = raw.map(Pid::from_raw);
                Self::LockedPid(Arc::new(Mutex::new(pid)))
            }
        }

        fn send(&self, signal: Signal) -> bool {
            match self {
                #[cfg(target_os = "linux")]
                Self::PidFd(fd) => {
                    let signal = rustix::process::Signal::from_named_raw(signal as i32);
                    signal.is_some_and(|signal| {
                        rustix::process::pidfd_send_signal(fd.as_fd(), signal).is_ok()
                    })
                }
                Self::LockedPid(locked) => {
                    let guard = locked.lock().unwrap_or_else(PoisonError::into_inner);
                    if let Some(pid) = *guard {
                        send_raw_under_lock(pid, signal);
                        true
                    } else {
                        false
                    }
                }
                #[cfg(target_os = "linux")]
                Self::Disarmed => false,
            }
        }

        fn locked_pid(&self) -> Option<&Arc<Mutex<Option<Pid>>>> {
            match self {
                Self::LockedPid(locked) => Some(locked),
                #[cfg(target_os = "linux")]
                Self::PidFd(_) | Self::Disarmed => None,
            }
        }

        pub(super) fn disarm(&self) {
            if let Some(locked) = self.locked_pid() {
                *locked.lock().unwrap_or_else(PoisonError::into_inner) = None;
            }
        }
    }

    /// Lock order: always acquire `ForwardSlot` before `SignalHandle::LockedPid`; never acquire
    /// `ForwardSlot` while holding `SignalHandle::LockedPid`.
    struct ForwardSlot {
        generation: u64,
        target: Option<SignalHandle>,
    }

    pub struct SignalForwarder {
        slot: Arc<Mutex<ForwardSlot>>,
        came: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
        #[cfg(test)]
        test_pending: Option<(Signal, Arc<AtomicBool>)>,
    }

    impl SignalForwarder {
        pub fn start_standard() -> Self {
            let _ = keep_ended_children();
            let came = Arc::new(AtomicBool::new(false));
            for signal in FORWARDED {
                let _ = signal_hook::flag::register(signal as i32, Arc::clone(&came));
            }
            Self::spawn_with_pending(came, watch(FORWARDED), None)
        }

        fn spawn_with_pending(
            came: Arc<AtomicBool>,
            pending: Came,
            #[cfg_attr(not(test), allow(unused_variables))] test_pending: Option<(
                Signal,
                Arc<AtomicBool>,
            )>,
        ) -> Self {
            let slot = Arc::new(Mutex::new(ForwardSlot {
                generation: 0,
                target: None,
            }));
            let stop = Arc::new(AtomicBool::new(false));
            let worker_slot = Arc::clone(&slot);
            let worker_stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                while !worker_stop.load(Ordering::Relaxed) {
                    {
                        // Synchronize target lookup, pending-flag consumption, and signal send
                        // with attach/detach so a switch cannot lose a pending signal to a stale
                        // child. Lock order: ForwardSlot -> SignalHandle::LockedPid.
                        let guard = worker_slot.lock().unwrap_or_else(PoisonError::into_inner);
                        if let Some(handle) = guard.target.as_ref() {
                            for (signal, flag) in &pending {
                                if flag.swap(false, Ordering::SeqCst) {
                                    handle.send(*signal);
                                }
                            }
                        }
                    }
                    std::thread::sleep(POLL);
                }
            });
            Self {
                slot,
                came,
                stop,
                #[cfg(test)]
                test_pending,
            }
        }

        #[cfg(test)]
        pub(super) fn start_manual_for_test(signal: Signal) -> Self {
            let flag = Arc::new(AtomicBool::new(false));
            let came = Arc::new(AtomicBool::new(false));
            Self::spawn_with_pending(
                came,
                vec![(signal, Arc::clone(&flag))],
                Some((signal, flag)),
            )
        }

        #[cfg(test)]
        pub(super) fn queue_for_test(&self) {
            if let Some((_, flag)) = &self.test_pending {
                flag.store(true, Ordering::SeqCst);
            }
        }

        #[cfg(test)]
        pub(super) fn pending_for_test(&self) -> bool {
            self.test_pending
                .as_ref()
                .is_some_and(|(_, flag)| flag.load(Ordering::SeqCst))
        }

        pub fn signalled(&self) -> Arc<AtomicBool> {
            Arc::clone(&self.came)
        }

        fn attach(&self, handle: SignalHandle) -> (Arc<Mutex<ForwardSlot>>, u64) {
            let mut guard = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
            guard.generation += 1;
            let generation = guard.generation;
            guard.target = Some(handle);
            (Arc::clone(&self.slot), generation)
        }

        #[cfg(test)]
        pub fn has_target(&self) -> bool {
            self.slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .target
                .is_some()
        }
    }

    impl Drop for SignalForwarder {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            self.slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .target = None;
        }
    }

    pub struct OwnedChild {
        child: Child,
        handle: SignalHandle,
        attached: Option<(Arc<Mutex<ForwardSlot>>, u64)>,
        #[cfg(not(target_os = "linux"))]
        following: Option<Following>,
        reaped: bool,
        status: Option<ExitStatus>,
    }

    impl OwnedChild {
        pub fn spawn(
            command: &Command,
            stdio: StdioConfig,
            clear_env: bool,
            forwarder: Option<&SignalForwarder>,
        ) -> io::Result<Self> {
            keep_ended_children()?;
            #[cfg(target_os = "linux")]
            {
                Self::spawn_via_become(command, stdio, clear_env, forwarder, ExecMode::Direct)
            }
            #[cfg(not(target_os = "linux"))]
            {
                let mut cmd = copy_command(command, clear_env);
                apply_stdio(&mut cmd, stdio);
                Self::from_command(cmd, forwarder)
            }
        }

        /// Starts the CLI as our own `exec` would, for a caller that takes this process for the CLI.
        #[cfg(target_os = "linux")]
        fn spawn_as_us(
            command: &Command,
            stdio: StdioConfig,
            forwarder: Option<&SignalForwarder>,
        ) -> io::Result<Self> {
            keep_ended_children()?;
            Self::spawn_via_become(command, stdio, false, forwarder, ExecMode::ShellFallback)
        }

        #[cfg(not(target_os = "linux"))]
        fn spawn_as_us(
            command: &Command,
            stdio: StdioConfig,
            forwarder: Option<&SignalForwarder>,
        ) -> io::Result<Self> {
            Self::spawn(command, stdio, false, forwarder)
        }

        #[cfg(target_os = "linux")]
        #[allow(clippy::disallowed_methods)]
        fn spawn_via_become(
            command: &Command,
            stdio: StdioConfig,
            clear_env: bool,
            forwarder: Option<&SignalForwarder>,
            mode: ExecMode,
        ) -> io::Result<Self> {
            let (err_read, err_write) = pipe2(OFlag::O_CLOEXEC)?;
            let mut cmd = ends_with_us(command, clear_env, err_write.as_raw_fd(), mode);
            apply_stdio(&mut cmd, stdio);
            let child = {
                let _guard = SPAWN_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
                let spawned = fcntl(&err_write, FcntlArg::F_SETFD(FdFlag::empty()))
                    .map_err(io::Error::from)
                    .and_then(|_| cmd.spawn());
                drop(err_write);
                spawned
            }?;
            let mut owned = Self::wrap(child, None);
            if let Some(error) = read_exec_error(err_read)? {
                let ended = owned.reap_now();
                // A signal that comes before the CLI runs ends it as it would a moment later.
                if !ended.is_ok_and(|status| status.signal().is_some()) {
                    return Err(error);
                }
            }
            if let Some(forwarder) = forwarder {
                owned.attach_forwarder(forwarder);
            }
            Ok(owned)
        }

        #[cfg(test)]
        pub fn spawn_direct(
            command: &Command,
            stdio: StdioConfig,
            forwarder: Option<&SignalForwarder>,
        ) -> io::Result<Self> {
            keep_ended_children()?;
            let mut cmd = copy_command(command, false);
            apply_stdio(&mut cmd, stdio);
            Self::from_command(cmd, forwarder)
        }

        #[allow(clippy::disallowed_methods)]
        fn from_command(mut cmd: Command, forwarder: Option<&SignalForwarder>) -> io::Result<Self> {
            let child = {
                let _guard = SPAWN_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
                cmd.spawn()?
            };
            Ok(Self::wrap(child, forwarder))
        }

        fn wrap(child: Child, forwarder: Option<&SignalForwarder>) -> Self {
            let handle = SignalHandle::open(&child);
            let attached = forwarder.map(|f| f.attach(handle.clone()));
            Self {
                child,
                handle,
                attached,
                #[cfg(not(target_os = "linux"))]
                following: None,
                reaped: false,
                status: None,
            }
        }

        #[cfg(test)]
        #[allow(clippy::disallowed_methods)]
        pub(super) fn spawn_locked_for_test(
            command: &Command,
            stdio: StdioConfig,
            forwarder: Option<&SignalForwarder>,
        ) -> io::Result<Self> {
            keep_ended_children()?;
            let mut cmd = copy_command(command, false);
            apply_stdio(&mut cmd, stdio);
            let child = {
                let _guard = SPAWN_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
                cmd.spawn()?
            };
            let pid = i32::try_from(child.id()).ok().map(Pid::from_raw);
            let handle = SignalHandle::LockedPid(Arc::new(Mutex::new(pid)));
            let attached = forwarder.map(|f| f.attach(handle.clone()));
            Ok(Self {
                child,
                handle,
                attached,
                #[cfg(not(target_os = "linux"))]
                following: None,
                reaped: false,
                status: None,
            })
        }

        #[cfg(any(test, target_os = "linux"))]
        pub(super) fn attach_forwarder(&mut self, forwarder: &SignalForwarder) {
            self.detach_forwarder();
            self.attached = Some(forwarder.attach(self.handle.clone()));
        }

        #[cfg(test)]
        pub(super) fn detach_forwarder_for_test(&mut self) {
            self.detach_forwarder();
        }

        pub fn take_stdin(&mut self) -> Option<ChildStdin> {
            self.child.stdin.take()
        }

        pub fn take_stdout(&mut self) -> Option<ChildStdout> {
            self.child.stdout.take()
        }

        pub fn take_stderr(&mut self) -> Option<ChildStderr> {
            self.child.stderr.take()
        }

        fn detach_forwarder(&mut self) {
            if let Some((slot, generation)) = self.attached.take() {
                let mut guard = slot.lock().unwrap_or_else(PoisonError::into_inner);
                if guard.generation == generation {
                    guard.target = None;
                }
            }
        }

        fn disarm_all(&mut self) {
            self.detach_forwarder();
            self.handle.disarm();
        }

        #[allow(clippy::disallowed_methods)]
        fn reap_now(&mut self) -> io::Result<ExitStatus> {
            if self.reaped {
                return self
                    .status
                    .ok_or_else(|| io::Error::other("child status unavailable"));
            }
            self.disarm_all();
            let result = self.child.wait();
            self.reaped = true;
            if let Ok(status) = result {
                self.status = Some(status);
            }
            result
        }

        #[allow(clippy::disallowed_methods)]
        pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
            if self.reaped {
                return Ok(self.status);
            }
            #[cfg(not(target_os = "linux"))]
            if let Some(following) = self.following.take() {
                // The macOS watcher goes by the pid, so it lets go before the child is reaped.
                let pid = self
                    .handle
                    .locked_pid()
                    .and_then(|locked| *locked.lock().unwrap_or_else(PoisonError::into_inner));
                if !pid.is_some_and(|pid| wait_ended_within(pid, Duration::ZERO)) {
                    self.following = Some(following);
                    return Ok(None);
                }
                following.release();
            }
            match &self.handle {
                SignalHandle::LockedPid(locked) => {
                    let mut guard = locked.lock().unwrap_or_else(PoisonError::into_inner);
                    let result = self.child.try_wait();
                    match result {
                        Ok(Some(status)) => {
                            *guard = None;
                            drop(guard);
                            self.detach_forwarder();
                            self.reaped = true;
                            self.status = Some(status);
                            Ok(Some(status))
                        }
                        Ok(None) => Ok(None),
                        Err(err) => {
                            *guard = None;
                            drop(guard);
                            self.detach_forwarder();
                            if err.raw_os_error() == Some(Errno::ECHILD as i32) {
                                self.reaped = true;
                            }
                            Err(err)
                        }
                    }
                }
                #[cfg(target_os = "linux")]
                SignalHandle::PidFd(_) | SignalHandle::Disarmed => {
                    let result = self.child.try_wait();
                    match result {
                        Ok(Some(status)) => {
                            self.detach_forwarder();
                            self.reaped = true;
                            self.status = Some(status);
                            Ok(Some(status))
                        }
                        Ok(None) => Ok(None),
                        Err(err) => {
                            if err.raw_os_error() == Some(Errno::ECHILD as i32) {
                                self.detach_forwarder();
                                self.reaped = true;
                            }
                            Err(err)
                        }
                    }
                }
            }
        }

        #[allow(clippy::disallowed_methods)]
        pub fn terminate(&mut self) {
            if self.reaped {
                return;
            }
            self.detach_forwarder();

            #[cfg(target_os = "linux")]
            if let SignalHandle::PidFd(fd) = &self.handle {
                let fd = Arc::clone(fd);
                if rustix::process::pidfd_send_signal(fd.as_fd(), rustix::process::Signal::TERM)
                    .is_ok()
                {
                    let mut exited = false;
                    let deadline = Instant::now() + GRACE;
                    while Instant::now() < deadline {
                        match poll_pidfd(fd.as_fd(), Some(deadline)) {
                            Ok(true) => {
                                exited = true;
                                break;
                            }
                            Ok(false) => {}
                            Err(_) => {
                                if let Ok(Some(status)) = self.child.try_wait() {
                                    self.reaped = true;
                                    self.status = Some(status);
                                    return;
                                }
                                std::thread::sleep(POLL);
                            }
                        }
                    }
                    if !exited {
                        let _ = rustix::process::pidfd_send_signal(
                            fd.as_fd(),
                            rustix::process::Signal::KILL,
                        );
                    }
                }
                let _ = self.reap_now();
                return;
            }

            #[cfg(not(target_os = "linux"))]
            if let Some(following) = self.following.take() {
                // Watcher is armed on the raw PID: never reap before the watcher lets go.
                let pid = match &self.handle {
                    SignalHandle::LockedPid(locked) => {
                        let guard = locked.lock().unwrap_or_else(PoisonError::into_inner);
                        if let Some(pid) = *guard {
                            send_raw_under_lock(pid, Signal::SIGTERM);
                        }
                        *guard
                    }
                };
                if let Some(pid) = pid
                    && !wait_ended_within(pid, GRACE)
                {
                    let _ = self.handle.send(Signal::SIGKILL);
                }
                following.release();
                let _ = self.reap_now();
                return;
            }

            // Locked single-owner terminate (macOS without watcher, or Linux fallback).
            if let Some(locked) = self.handle.locked_pid().cloned() {
                let mut guard = locked.lock().unwrap_or_else(PoisonError::into_inner);
                match self.child.try_wait() {
                    Ok(Some(status)) => {
                        *guard = None;
                        self.reaped = true;
                        self.status = Some(status);
                        return;
                    }
                    Err(_) => {
                        *guard = None;
                        self.reaped = true;
                        return;
                    }
                    Ok(None) => {
                        if let Some(pid) = *guard {
                            send_raw_under_lock(pid, Signal::SIGTERM);
                        }
                    }
                }
                drop(guard);

                let deadline = Instant::now() + GRACE;
                while Instant::now() < deadline {
                    let mut guard = locked.lock().unwrap_or_else(PoisonError::into_inner);
                    match self.child.try_wait() {
                        Ok(Some(status)) => {
                            *guard = None;
                            self.reaped = true;
                            self.status = Some(status);
                            return;
                        }
                        Err(_) => {
                            *guard = None;
                            self.reaped = true;
                            return;
                        }
                        Ok(None) => {}
                    }
                    drop(guard);
                    std::thread::sleep(POLL);
                }

                let mut guard = locked.lock().unwrap_or_else(PoisonError::into_inner);
                if matches!(self.child.try_wait(), Ok(None))
                    && let Some(pid) = *guard
                {
                    send_raw_under_lock(pid, Signal::SIGKILL);
                }
                *guard = None;
                drop(guard);
            }
            let _ = self.reap_now();
        }

        #[allow(clippy::disallowed_methods)]
        pub fn wait(&mut self) -> io::Result<ExitStatus> {
            if self.reaped {
                return self
                    .status
                    .ok_or_else(|| io::Error::other("child status unavailable"));
            }

            #[cfg(not(target_os = "linux"))]
            if let Some(following) = self.following.take() {
                following.release();
            }

            if self.attached.is_some()
                && let Some(result) = self.wait_unreaped_while_forwarded()
            {
                return result;
            }
            self.reap_now()
        }

        #[allow(clippy::disallowed_methods)]
        fn wait_unreaped_while_forwarded(&mut self) -> Option<io::Result<ExitStatus>> {
            #[cfg(target_os = "linux")]
            if let SignalHandle::PidFd(fd) = &self.handle {
                if poll_pidfd(fd.as_fd(), None).is_ok() {
                    self.detach_forwarder();
                    return None;
                }
                // poll_pidfd failed: keep the pidfd forwarder active across wait(). Because
                // pidfd_send_signal targets the kernel process object, signals after reap return
                // ESRCH and cannot reach a reused PID.
                let result = self.child.wait();
                self.detach_forwarder();
                self.reaped = true;
                if let Ok(status) = result {
                    self.status = Some(status);
                }
                return Some(result);
            }

            if let Some(locked) = self.handle.locked_pid().cloned() {
                let pid = *locked.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(pid) = pid
                    && wait_ended(pid).is_ok()
                {
                    self.disarm_all();
                    return None;
                }
                // Fallback when waitid/kevent fails: each try_wait can reap, so hold the lock.
                loop {
                    let mut guard = locked.lock().unwrap_or_else(PoisonError::into_inner);
                    match self.child.try_wait() {
                        Ok(Some(status)) => {
                            *guard = None;
                            drop(guard);
                            self.detach_forwarder();
                            self.reaped = true;
                            self.status = Some(status);
                            return Some(Ok(status));
                        }
                        Err(err) => {
                            *guard = None;
                            drop(guard);
                            self.detach_forwarder();
                            self.reaped = true;
                            return Some(Err(err));
                        }
                        Ok(None) => {}
                    }
                    drop(guard);
                    std::thread::sleep(POLL);
                }
            }
            None
        }

        /// Its pid is its own until the child is reaped.
        #[allow(clippy::disallowed_methods)]
        fn pid(&self) -> u32 {
            self.child.id()
        }

        /// For a child that has nothing to put in order.
        fn kill(&mut self) {
            if !self.reaped {
                self.handle.send(Signal::SIGKILL);
                let _ = self.reap_now();
            }
        }

        /// The child's next news. Without any this waits, or if it does not `wait`, returns
        /// `StillAlive`.
        fn news(&mut self, wait: bool, witness: &mut Witness) -> nix::Result<WaitStatus> {
            let pid = i32::try_from(self.pid()).map_err(|_| Errno::EINVAL)?;
            let pid = Pid::from_raw(pid);
            loop {
                let ahead = look_ahead(pid, wait);
                let news = self.take(pid, ahead, witness);
                if !wait || news != Ok(WaitStatus::StillAlive) {
                    return news;
                }
                // Else the news was over by now, as a stop is once the CLI goes on, or the system
                // cannot tell ahead.
                if ahead.is_err() {
                    std::thread::sleep(POLL);
                }
            }
        }

        /// Takes the news that a look saw `ahead`. To take the news of the child's end reaps it, and the
        /// child can end right after that look. The witness signals it too, so where it does, it ends
        /// before any wait that can reap, and the news of a stop is taken by one that cannot.
        fn take(
            &mut self,
            pid: Pid,
            ahead: nix::Result<WaitStatus>,
            witness: &mut Witness,
        ) -> nix::Result<WaitStatus> {
            match ahead {
                Ok(WaitStatus::StillAlive) => return ahead,
                Ok(WaitStatus::Exited(..) | WaitStatus::Signaled(..)) => witness.end(),
                Ok(_) => {
                    let stops = WaitPidFlag::WSTOPPED | WaitPidFlag::WCONTINUED;
                    return match without_reaping(pid, stops | WaitPidFlag::WNOHANG) {
                        // It has ended since, which the next look tells.
                        Err(Errno::ECHILD) => Ok(WaitStatus::StillAlive),
                        news => news,
                    };
                }
                Err(_) if cfg!(target_os = "linux") => witness.end(),
                Err(_) => {}
            }
            let any = WaitPidFlag::WUNTRACED | WaitPidFlag::WCONTINUED | WaitPidFlag::WNOHANG;
            let locked = self.handle.locked_pid().cloned();
            let mut owner = locked
                .as_ref()
                .map(|locked| locked.lock().unwrap_or_else(PoisonError::into_inner));
            let news = waitpid(pid, Some(any));
            self.status = match news {
                Ok(WaitStatus::Exited(_, code)) => Some(ExitStatus::from_raw(code << 8)),
                Ok(WaitStatus::Signaled(_, signal, _)) => Some(ExitStatus::from_raw(signal as i32)),
                _ => None,
            };
            self.reaped = self.status.is_some() || news == Err(Errno::ECHILD);
            if let Some(pid) = owner.as_deref_mut().filter(|_| self.reaped) {
                *pid = None;
            }
            news
        }

        #[cfg(all(test, target_os = "linux"))]
        pub fn uses_pidfd(&self) -> bool {
            matches!(self.handle, SignalHandle::PidFd(_))
        }
    }

    impl Drop for OwnedChild {
        fn drop(&mut self) {
            if !self.reaped {
                self.terminate();
            } else {
                self.disarm_all();
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn poll_pidfd(fd: BorrowedFd<'_>, deadline: Option<Instant>) -> nix::Result<bool> {
        loop {
            let timeout = match deadline {
                Some(deadline) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        PollTimeout::ZERO
                    } else {
                        PollTimeout::try_from(remaining).unwrap_or(PollTimeout::ZERO)
                    }
                }
                None => PollTimeout::NONE,
            };
            let mut fds = [PollFd::new(fd, PollFlags::POLLIN)];
            match poll(&mut fds, timeout) {
                Err(Errno::EINTR) => {
                    if deadline.is_some_and(|limit| Instant::now() >= limit) {
                        return Ok(false);
                    }
                }
                Ok(0) => return Ok(false),
                Ok(_) => return Ok(true),
                Err(err) => return Err(err),
            }
        }
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn poll_pidfd_for_test(
        child: &OwnedChild,
        deadline: Instant,
    ) -> Option<nix::Result<bool>> {
        match &child.handle {
            SignalHandle::PidFd(fd) => Some(poll_pidfd(fd.as_fd(), Some(deadline))),
            _ => None,
        }
    }

    fn wait_ended(pid: Pid) -> nix::Result<()> {
        loop {
            match ended(pid) {
                Err(Errno::EINTR) => {}
                ended => return ended,
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn ended(pid: Pid) -> nix::Result<()> {
        use nix::sys::wait::{Id, WaitPidFlag, waitid};
        let flags = WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT;
        waitid(Id::Pid(pid), flags).map(drop)
    }

    /// nix has no `waitid` for macOS.
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn ended(pid: Pid) -> nix::Result<()> {
        ended_with_timeout(pid, None).map(drop)
    }

    #[cfg(not(target_os = "linux"))]
    fn wait_ended_within(pid: Pid, wait: Duration) -> bool {
        let deadline = Instant::now() + wait;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match ended_with_timeout(pid, Some(remaining)) {
                Ok(true) => return true,
                Ok(false) => return false,
                Err(Errno::EINTR) => {
                    if Instant::now() >= deadline {
                        return false;
                    }
                }
                Err(_) => return false,
            }
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn ended_with_timeout(pid: Pid, timeout: Option<Duration>) -> nix::Result<bool> {
        use nix::sys::event::{EvFlags, EventFilter, FilterFlag, KEvent, Kqueue};
        let pid = usize::try_from(pid.as_raw()).map_err(|_| Errno::EINVAL)?;
        let exit = KEvent::new(
            pid,
            EventFilter::EVFILT_PROC,
            EvFlags::EV_ADD | EvFlags::EV_ONESHOT,
            FilterFlag::NOTE_EXIT,
            0,
            0,
        );
        let mut event = [exit];
        let spec = timeout.map(|d| nix::libc::timespec {
            tv_sec: i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
            tv_nsec: i64::from(d.subsec_nanos()),
        });
        let count = Kqueue::new()?.kevent(&[exit], &mut event, spec)?;
        if count == 0 {
            return Ok(false);
        }
        let [event] = event;
        if !event.flags().contains(EvFlags::EV_ERROR) {
            return Ok(true);
        }
        match i32::try_from(event.data()).map(Errno::from_raw) {
            // It had ended already.
            Ok(Errno::ESRCH) => Ok(true),
            error => Err(error.unwrap_or(Errno::EINVAL)),
        }
    }

    /// The flag belongs to this end of the pipe only, so the other one still waits as before.
    fn never_waits(pipe: impl AsFd) -> io::Result<()> {
        let flags = OFlag::from_bits_retain(fcntl(&pipe, FcntlArg::F_GETFL)?);
        fcntl(&pipe, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
        Ok(())
    }

    pub struct Input(ChildStdin);

    impl Input {
        pub fn new(stdin: ChildStdin) -> io::Result<Self> {
            never_waits(&stdin)?;
            Ok(Self(stdin))
        }

        pub fn write(&self, bytes: &[u8]) -> io::Result<usize> {
            (&self.0).write(bytes)
        }

        pub fn wait_for_room(&self) {
            let moment = PollTimeout::try_from(POLL).unwrap_or(PollTimeout::ZERO);
            let _ = poll(
                &mut [PollFd::new(self.0.as_fd(), PollFlags::POLLOUT)],
                moment,
            );
        }

        /// Fails with `WouldBlock` while a write of one more byte might have to wait. None waits here.
        pub fn room_for_one(&self) -> io::Result<()> {
            Ok(())
        }

        /// Whether the write under way got through, or `None` while nobody can tell. There is none here.
        pub fn landed(&self, _wait: Duration) -> Option<bool> {
            Some(false)
        }
    }

    /// What the last news of the CLI said of it.
    enum Cli {
        Runs,
        Stopped(Signal),
        /// It was, we stopped too, and somebody let us go on.
        WeGoOn,
    }

    /// Keeps the terminal's stops off this thread and those it starts from here on. They go to the whole group, so the CLI
    /// stops by itself, or it does not and we may not either.
    fn hold_stops() {
        let _ = SigSet::from_iter(STOPS).thread_block();
    }

    /// Notes the stops that we hold, as a handler does for other signals.
    fn watch_stops() -> Came {
        let stops = Came::from(STOPS.map(|signal| (signal, Arc::default())));
        let noted = stops.clone();
        std::thread::spawn(move || {
            loop {
                match SigSet::from_iter(STOPS).wait() {
                    Ok(stop) => note(&noted, stop),
                    Err(_) => std::thread::sleep(POLL),
                }
            }
        });
        stops
    }

    fn note(signals: &Came, came: Signal) {
        for (_, flag) in signals.iter().filter(|(signal, _)| *signal == came) {
            flag.store(true, Ordering::SeqCst);
        }
    }

    /// Stops us by the signal that stopped the CLI, so the shell says the same as without us. It is for this thread, or the one
    /// of `watch_stops` could take it.
    fn stop_by(signal: Signal) {
        let _ = pthread_kill(pthread_self(), signal);
        if STOPS.contains(&signal) {
            let _ = SigSet::from(signal).thread_unblock();
            hold_stops();
        }
    }

    pub fn run_in_foreground(command: &Command, started: impl FnOnce()) -> io::Result<ExitStatus> {
        keep_ended_children()?;
        // First, so it notes whatever we get to pass on.
        let mut witness = Witness::start();
        let watched = [&FORWARDED[..], &OTHERS].concat();
        // A handler ends in the CLI as the default action, which would end what `nohup` keeps alive. So a signal that our
        // caller ignores gets its handler only once the CLI has the same from us.
        let ignored = ignored(&watched);
        let (late, early): (Vec<_>, Vec<_>) = watched
            .into_iter()
            .partition(|signal| ignored.contains(signal));
        // The others get it before the CLI runs, or a Ctrl-C right after its start would end us and leave it at the terminal.
        let mut signals = watch(early);
        let mut child = OwnedChild::spawn_as_us(command, StdioConfig::inherit(), None)?;
        if child.reaped {
            return child.wait();
        }
        witness.meet(&child);
        // One that came before that is for the CLI too, whoever got it.
        let missed = missed(&child, &signals);
        for signal in &missed {
            child.handle.send(*signal);
        }
        witness.forget(&missed, &signals);
        signals.extend(watch(late));
        // After that, because a child starts with the signals held that its parent holds.
        hold_stops();
        signals.extend(watch_stops());
        started();
        let signals = Arc::new(signals);
        pass_on_ours(
            child.handle.clone(),
            Arc::clone(&signals),
            Arc::clone(&witness.notes),
        );
        Ok(wait(&mut child, &mut witness, &signals))
    }

    /// A process of this program in our process group that only counts signals. One for the whole group, as a key at the
    /// terminal or `kill 0` sends it, comes to the witness and to the CLI. One for us alone comes to neither, and the system
    /// does not tell us which of the two it was. It also acts while we cannot, see [`Pair`]. It ends with us.
    struct Witness {
        process: Option<OwnedChild>,
        notes: Arc<Mutex<Option<Notes>>>,
    }

    impl Witness {
        fn start() -> Self {
            let mut process = Self::spawn().ok();
            let notes = process.as_mut().and_then(|process| {
                Some(Notes {
                    questions: process.take_stdin()?,
                    answers: process.take_stdout()?,
                })
            });
            Self {
                process,
                notes: Arc::new(Mutex::new(notes)),
            }
        }

        fn spawn() -> io::Result<OwnedChild> {
            let mut program = PathBuf::from("/proc/self/exe");
            if !program.exists() {
                program = std::env::current_exe()?;
            }
            let mut command = Command::new(program);
            command.arg0(super::WITNESS).stderr(Stdio::null());
            command.stdin(Stdio::piped()).stdout(Stdio::piped());
            // It starts with all signals held, so they wait until it can count them.
            let ours = SigSet::all().thread_swap_mask(SigmaskHow::SIG_SETMASK)?;
            let process = OwnedChild::from_command(command, None);
            ours.thread_set_mask()?;
            process
        }

        /// It answers nothing before it knows the CLI.
        fn meet(&self, cli: &OwnedChild) {
            let mut notes = self.notes.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(notes) = notes.as_mut() {
                let _ = notes.questions.write_all(&cli.pid().to_ne_bytes());
            }
        }

        /// A SIGSTOP for the group stops the witness too, and somebody can have let only us go on. Returns whether that was so,
        /// where the system tells.
        fn wake(&self) -> bool {
            let Some(process) = &self.process else {
                return false;
            };
            let state = state(process.pid());
            if state.is_none_or(|state| state == 'T') {
                process.handle.send(Signal::SIGCONT);
            }
            state == Some('T')
        }

        /// Whether the CLI stopped only because we did. Whoever let us go on means the CLI too then.
        fn stopped_it_with_us(&self) -> bool {
            if self.wake() {
                return true;
            }
            let mut notes = self.notes.lock().unwrap_or_else(PoisonError::into_inner);
            notes
                .as_mut()
                .and_then(|notes| notes.count(Signal::SIGSTOP))
                > Some(0)
        }

        /// It sends the CLI no signal from here on.
        fn end(&mut self) {
            if let Some(mut process) = self.process.take() {
                process.kill();
            }
        }

        /// Takes each of these signals that has come so far as done with.
        fn forget(&self, done: &[Signal], signals: &Came) {
            let mut notes = self.notes.lock().unwrap_or_else(PoisonError::into_inner);
            for (signal, came) in signals.iter().filter(|(signal, _)| done.contains(signal)) {
                let mut taken = || {
                    let count = notes.as_mut().and_then(|notes| notes.count(*signal));
                    (came.swap(false, Ordering::SeqCst), count > Some(0))
                };
                let (ours, groups) = taken();
                if ours != groups {
                    // It has yet to come to one of us two.
                    std::thread::sleep(POLL);
                    taken();
                }
            }
        }
    }

    impl Drop for Witness {
        fn drop(&mut self) {
            self.end();
        }
    }

    /// Reads the process id of the CLI from stdin, and then signal numbers. Answers each of those with how often that signal
    /// came since it was last asked for, and SIGSTOP with whether it has sent the CLI one.
    pub fn witness() -> i32 {
        let signals = FORWARDED.into_iter().chain(OTHERS).chain(STOPS);
        let counted: Vec<_> = signals
            .filter_map(|signal| Some((signal, calls(signal).ok()?)))
            .collect();
        let continued = calls(Signal::SIGCONT);
        let _ = SigSet::empty().thread_set_mask();
        let Ok(mut pair) = continued.and_then(Pair::on_stdin) else {
            return 1;
        };
        while let Some(question) = pair.question() {
            let mut signals = counted.iter();
            let asked = signals.find(|(signal, _)| *signal as i32 == i32::from(question));
            let held = || u8::from(std::mem::take(&mut pair.held));
            let answer = [asked.map_or_else(held, |(_, calls)| came(calls))];
            let mut answers = io::stdout();
            if answers.write_all(&answer).is_err() || answers.flush().is_err() {
                break;
            }
        }
        0
    }

    /// From here on each of these signals writes a byte.
    fn calls(signal: Signal) -> io::Result<PipeReader> {
        let (calls, call) = io::pipe()?;
        never_waits(&calls)?;
        signal_hook::low_level::pipe::register(signal as i32, call)?;
        Ok(calls)
    }

    /// How many since the last time.
    fn came(mut calls: &PipeReader) -> u8 {
        let read = calls.read(&mut [0; 255]).unwrap_or(0);
        u8::try_from(read).unwrap_or(u8::MAX)
    }

    /// The wrapper and the CLI, for the witness to keep in step. Nobody can hold a SIGSTOP, so one can stop the wrapper alone, and
    /// so can a second SIGTSTP right after it went on. The shell has its prompt back then, and on Linux a CLI that still waits
    /// in `read` would take the next command typed there. macOS looks again who has the terminal before it hands out a line.
    struct Pair {
        questions: File,
        wrapper: Other,
        cli: Other,
        /// The witness's own SIGCONT, which a shell sends to the whole group.
        continued: PipeReader,
        /// Both were stopped, and the group has not gone on since.
        both_stopped: bool,
        /// The witness stopped the CLI. The wrapper has not asked for that since, nor has the group gone on.
        held: bool,
        /// Only the wrapper was stopped at the last look.
        apart: bool,
    }

    /// A process that is not the witness's own child. It keeps its pid while the witness can ask for it: the wrapper reaps
    /// the CLI only after the witness.
    struct Other {
        pid: u32,
        handle: SignalHandle,
    }

    impl Other {
        fn new(pid: u32) -> Self {
            let handle = SignalHandle::of(pid);
            Self { pid, handle }
        }
    }

    impl Pair {
        fn on_stdin(continued: PipeReader) -> io::Result<Self> {
            // Without a buffer, so `poll` knows of everything that is still unread.
            let mut questions = File::from(io::stdin().as_fd().try_clone_to_owned()?);
            let mut cli = [0; 4];
            questions.read_exact(&mut cli)?;
            Ok(Self {
                questions,
                wrapper: Other::new(parent_id()),
                cli: Other::new(u32::from_ne_bytes(cli)),
                continued,
                both_stopped: false,
                held: false,
                apart: false,
            })
        }

        /// Waits for the wrapper's next question. There is none once it is gone.
        fn question(&mut self) -> Option<u8> {
            // A pid alone can be another process's by the time a signal is out. A `pidfd` never is.
            let both = [&self.wrapper, &self.cli];
            let acts = both.iter().all(|one| one.handle.locked_pid().is_none());
            let pause = PollTimeout::try_from(POLL).ok().filter(|_| acts);
            loop {
                let mut unread = [PollFd::new(self.questions.as_fd(), PollFlags::POLLIN)];
                match poll(&mut unread, pause) {
                    Ok(0) => self.look(),
                    Err(Errno::EINTR) => {}
                    _ => break,
                }
            }
            let mut question = [0];
            self.questions.read_exact(&mut question).ok()?;
            Some(question[0])
        }

        fn look(&mut self) {
            self.group_went_on();
            let was_apart = std::mem::take(&mut self.apart);
            if state(self.wrapper.pid) != Some('T') {
                self.both_stopped = false;
            } else if state(self.cli.pid).is_none_or(|state| "TtZX".contains(state)) {
                self.both_stopped = true;
            } else if !was_apart {
                // One of the two can be a moment ahead of the other.
                self.apart = true;
            } else if self.both_stopped {
                // Somebody let only the CLI go on.
                self.wrapper.handle.send(Signal::SIGCONT);
            } else {
                self.cli.handle.send(Signal::SIGSTOP);
                self.held = true;
                if self.group_went_on() {
                    // Maybe before that stop.
                    self.cli.handle.send(Signal::SIGCONT);
                }
            }
        }

        fn group_went_on(&mut self) -> bool {
            let went_on = came(&self.continued) > 0;
            if went_on {
                (self.both_stopped, self.held) = (false, false);
            }
            went_on
        }
    }

    struct Notes {
        questions: ChildStdin,
        answers: ChildStdout,
    }

    impl Notes {
        /// How often the witness got this signal since the last question about it. `None` when it does not say.
        fn count(&mut self, signal: Signal) -> Option<u32> {
            self.questions.write_all(&[signal as u8]).ok()?;
            let mut answer = [PollFd::new(self.answers.as_fd(), PollFlags::POLLIN)];
            loop {
                match poll(&mut answer, PollTimeout::from(ANSWER)) {
                    Ok(1..) => break,
                    Err(Errno::EINTR) => {}
                    _ => return None,
                }
            }
            let mut count = [0];
            self.answers.read_exact(&mut count).ok()?;
            Some(count[0].into())
        }
    }

    /// Sends the CLI each signal that came to us and not to it.
    fn pass_on_ours(cli: SignalHandle, signals: Arc<Came>, notes: Arc<Mutex<Option<Notes>>>) {
        std::thread::spawn(move || {
            loop {
                for (signal, came) in signals.iter() {
                    if came.load(Ordering::SeqCst) && was_for_us(*signal, came, &notes) {
                        cli.send(*signal);
                    }
                }
                std::thread::sleep(POLL);
            }
        });
    }

    /// Whether this signal came to us more often than to the whole group.
    fn was_for_us(signal: Signal, came: &AtomicBool, notes: &Mutex<Option<Notes>>) -> bool {
        let mut notes = notes.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut ours, mut groups) = (0, 0);
        while came.swap(false, Ordering::SeqCst) {
            ours += 1;
            // The system signals the processes of a group one by one, so the witness may have yet to get it.
            std::thread::sleep(POLL);
            let Some(count) = notes.as_mut().and_then(|notes| notes.count(signal)) else {
                *notes = None;
                return !from_keys(signal);
            };
            groups += count;
            if ours > groups {
                return true;
            }
            if ours < groups {
                // And we may have yet to get the next one.
                std::thread::sleep(POLL);
            }
        }
        false
    }

    /// Most of these come from a terminal, so for the whole group, and a CLI can take a second one for another request.
    fn from_keys(signal: Signal) -> bool {
        [Signal::SIGINT, Signal::SIGQUIT].contains(&signal) || STOPS.contains(&signal)
    }

    /// Which signals came to us before the CLI ran. It never got those, also when they were for the whole group. A CLI that has
    /// no handler for a signal would have ended on it. Only Linux tells whether it has one.
    fn missed(child: &OwnedChild, signals: &Came) -> Vec<Signal> {
        let came = signals
            .iter()
            .filter(|(_, came)| came.load(Ordering::SeqCst));
        let came: Vec<_> = came.map(|(signal, _)| *signal).collect();
        let handled = in_proc(&child.pid().to_string(), "SigCgt:", &came);
        let missed = |signal: &Signal| {
            let handled = handled.as_ref().map(|handled| handled.contains(signal));
            !handled.unwrap_or(from_keys(*signal))
        };
        came.iter().copied().filter(missed).collect()
    }

    /// What Linux tells of a process in `/proc`, on the line that begins with `name`.
    fn status(process: &str, name: &str) -> Option<String> {
        let status = std::fs::read_to_string(format!("/proc/{process}/status")).ok()?;
        let line = status.lines().find_map(|line| line.strip_prefix(name))?;
        Some(line.trim().to_owned())
    }

    /// `T` for one that is stopped.
    fn state(process: u32) -> Option<char> {
        status(&process.to_string(), "State:")?.chars().next()
    }

    /// Which of these signals are in that set of a process.
    fn in_proc(process: &str, set: &str, signals: &[Signal]) -> Option<Vec<Signal>> {
        let mask = u64::from_str_radix(&status(process, set)?, 16).ok()?;
        let is_in = |signal: &Signal| mask >> (*signal as i32 - 1) & 1 == 1;
        Some(signals.iter().copied().filter(is_in).collect())
    }

    /// Which of these signals our caller had ignored when it started us. Without `/proc` only a call that is unsafe tells.
    fn ignored(signals: &[Signal]) -> Vec<Signal> {
        in_proc("self", "SigIgn:", signals).unwrap_or_else(|| ignored_by_a_shell(signals))
    }

    /// What it prints on stdout, if it ends well.
    fn output_of(mut command: Command) -> Option<String> {
        command.stdin(Stdio::null()).stderr(Stdio::null());
        command.stdout(Stdio::piped());
        let mut child = OwnedChild::from_command(command, None).ok()?;
        let mut printed = String::new();
        child.take_stdout()?.read_to_string(&mut printed).ok()?;
        child.wait().ok()?.success().then_some(printed)
    }

    /// A shell starts with the same signals ignored as we did, and cannot trap those.
    fn ignored_by_a_shell(signals: &[Signal]) -> Vec<Signal> {
        let numbers = signals.iter().map(|signal| *signal as i32);
        let script: String = numbers
            .map(|number| format!("trap 'echo {number}' {number}; kill -{number} $$\n"))
            .collect();
        let mut shell = Command::new("/bin/sh");
        shell.args(["-c", &script]);
        let Some(trapped) = output_of(shell) else {
            return Vec::new();
        };
        let trapped: Vec<&str> = trapped.lines().collect();
        let is_ignored =
            |signal: &Signal| !trapped.contains(&(*signal as i32).to_string().as_str());
        signals.iter().copied().filter(is_ignored).collect()
    }

    /// The next news, left for [`OwnedChild::take`].
    fn look_ahead(pid: Pid, wait: bool) -> nix::Result<WaitStatus> {
        let mut flags = WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT;
        flags |= WaitPidFlag::WSTOPPED | WaitPidFlag::WCONTINUED;
        flags.set(WaitPidFlag::WNOHANG, !wait);
        without_reaping(pid, flags)
    }

    /// Unlike `waitpid`, this tells of an end only if `flags` ask for it, and can leave it there.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn without_reaping(pid: Pid, flags: WaitPidFlag) -> nix::Result<WaitStatus> {
        use nix::sys::wait::{Id, waitid};
        loop {
            match waitid(Id::Pid(pid), flags) {
                Err(Errno::EINTR) => {}
                news => return news,
            }
        }
    }

    /// nix has no `waitid` for macOS.
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn without_reaping(_pid: Pid, _flags: WaitPidFlag) -> nix::Result<WaitStatus> {
        Err(Errno::ENOSYS)
    }

    fn wait(child: &mut OwnedChild, witness: &mut Witness, signals: &Came) -> ExitStatus {
        let mut cli = Cli::Runs;
        loop {
            // By the time we act on a stop it can be over: a signal to the group also stops and continues us, between any two
            // steps. To stop for an old one would leave the shell and a running CLI both reading the terminal. So each step
            // first asks for later news.
            let wait = matches!(cli, Cli::Runs);
            let news = child.news(wait, witness);
            if let Some(status) = child.status {
                return status;
            }
            match (news, &cli) {
                (Ok(WaitStatus::Stopped(_, signal)), _) => {
                    cli = Cli::Stopped(signal);
                    if !STOPS.contains(&signal) {
                        // Nobody can hold a SIGSTOP. One for the group is about to stop us too, and if it did so between the
                        // next look and our own stop, we would stop once more after the shell let us go on.
                        std::thread::sleep(POLL);
                        if witness.stopped_it_with_us() {
                            cli = Cli::WeGoOn;
                        }
                    }
                    // Now, because after our own stop this could take so long that it swallows a new one.
                    witness.forget(&STOPS, signals);
                }
                // Our parent sees only us, so a CLI that stopped alone would leave the terminal without a shell.
                (Ok(WaitStatus::StillAlive), Cli::Stopped(signal)) if still_stopped(child) => {
                    stop_by(*signal);
                    // Whoever let us go on undid what came until then.
                    witness.wake();
                    witness.forget(&STOPS, signals);
                    cli = Cli::WeGoOn;
                }
                // A shell continues the group. Whoever continued only us means the CLI.
                (Ok(WaitStatus::StillAlive), Cli::WeGoOn) => {
                    child.handle.send(Signal::SIGCONT);
                    cli = Cli::Runs;
                }
                (Ok(_), _) => cli = Cli::Runs,
                (Err(Errno::EINTR), _) => {}
                (Err(_), _) => return ExitStatus::from_raw(1 << 8),
            }
        }
    }

    /// Whether no later news of a stopped CLI means that it still is. On Linux there is none either from the moment a CLI that
    /// went on begins to end, and then nobody would let us go on.
    fn still_stopped(child: &OwnedChild) -> bool {
        state(child.pid()).is_none_or(|state| "Tt".contains(state))
    }

    /// Reads the CLI's pid, then a line that says the CLI has ended. Its input ends without that
    /// line when this process is killed: SIGKILL leaves this process no time to act itself.
    #[cfg(not(target_os = "linux"))]
    const WATCH: &str = r#"read -r pid && ! read -r ended && kill -9 "$pid""#;

    /// The start of `cli` through this program at `exe`, which `run` tells with `mode` and `with`
    /// what to do first.
    fn through(exe: &Path, mode: &str, with: &str, cli: &Command, clear_env: bool) -> Command {
        let mut command = Command::new(exe);
        command
            .arg0(env!("CARGO_PKG_NAME"))
            .args([mode, with])
            .arg(cli.get_program())
            .args(cli.get_args());
        if clear_env {
            command.env_clear();
        }
        if let Some(dir) = cli.get_current_dir() {
            command.current_dir(dir);
        }
        for (name, value) in cli.get_envs() {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
        command
    }

    /// The kernel ends the CLI with this process. It knows the CLI itself, not its pid, so there
    /// is nothing to let go of.
    #[cfg(target_os = "linux")]
    pub struct StandIn;

    #[cfg(target_os = "linux")]
    impl StandIn {
        pub fn start() -> io::Result<Self> {
            keep_ended_children().map(|()| Self)
        }

        pub fn spawn(
            self,
            cli: &Command,
            stdio: StdioConfig,
            forwarder: &SignalForwarder,
        ) -> io::Result<OwnedChild> {
            OwnedChild::spawn_as_us(cli, stdio, Some(forwarder))
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub struct StandIn {
        watcher: Option<Child>,
        line: Option<ChildStdin>,
    }

    /// A stand-in whose watcher lets go by itself once the CLI has ended.
    #[cfg(not(target_os = "linux"))]
    struct Following(JoinHandle<()>);

    #[cfg(not(target_os = "linux"))]
    impl StandIn {
        #[allow(clippy::disallowed_methods)]
        pub fn start() -> io::Result<Self> {
            keep_ended_children()?;
            // In a group of its own, so that a signal to the caller's group does not end it first.
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", WATCH])
                .env_clear()
                .current_dir("/")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0);
            let mut watcher = {
                let _guard = SPAWN_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
                cmd.spawn()?
            };
            let line = watcher.stdin.take().ok_or(io::ErrorKind::BrokenPipe)?;
            Ok(Self {
                watcher: Some(watcher),
                line: Some(line),
            })
        }

        #[allow(clippy::disallowed_methods)]
        pub fn spawn(
            self,
            cli: &Command,
            stdio: StdioConfig,
            forwarder: &SignalForwarder,
        ) -> io::Result<OwnedChild> {
            let line = self.line.as_ref().ok_or(io::ErrorKind::BrokenPipe)?;
            let line_fd = line.as_raw_fd().to_string();
            let mut cmd = through(&std::env::current_exe()?, BECOME, &line_fd, cli, false);
            apply_stdio(&mut cmd, stdio);
            let child = {
                let _guard = SPAWN_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
                let spawned = fcntl(line, FcntlArg::F_SETFD(FdFlag::empty()))
                    .map_err(io::Error::from)
                    .and_then(|_| cmd.spawn());
                let _ = fcntl(line, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC));
                spawned
            }?;
            let raw_pid = i32::try_from(child.id()).ok().map(Pid::from_raw);
            let mut owned = OwnedChild::wrap(child, Some(forwarder));
            owned.following = Some(self.follow(raw_pid));
            Ok(owned)
        }

        fn follow(self, pid: Option<Pid>) -> Following {
            Following(std::thread::spawn(move || {
                // It can fail for want of a descriptor. If it keeps failing, a CLI that may outlive
                // a killed wrapper is better than a signal to another process.
                if let Some(pid) = pid {
                    let mut tries = 0..GRACE.as_millis() / POLL.as_millis();
                    while wait_ended(pid).is_err() && tries.next().is_some() {
                        std::thread::sleep(POLL);
                    }
                }
                self.let_go();
            }))
        }

        #[allow(clippy::disallowed_methods)]
        pub(super) fn let_go(mut self) {
            self.release_watcher();
        }

        #[allow(clippy::disallowed_methods)]
        fn release_watcher(&mut self) {
            if let Some(mut line) = self.line.take() {
                let _ = line.write_all(b"ended\n");
                // A CLI that ended before it told its pid leaves the watcher waiting for one more line.
                drop(line);
            }
            if let Some(mut watcher) = self.watcher.take() {
                let _ = watcher.wait();
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    impl Drop for StandIn {
        fn drop(&mut self) {
            self.release_watcher();
        }
    }

    #[cfg(not(target_os = "linux"))]
    impl Following {
        /// Waits until the watcher has let go. Comes before the CLI is reaped: until this returns,
        /// the watcher may still kill its pid.
        fn release(self) {
            let _ = self.0.join();
        }
    }

    pub fn end_as(cli: ExitStatus) -> i32 {
        if let Some(signal) = cli.signal() {
            let _ = signal_hook::low_level::emulate_default_handler(signal);
        }
        exit_code(cli)
    }

    #[cfg(not(target_os = "linux"))]
    pub fn try_become_cli(with: &OsStr, cli: &[OsString]) -> Option<i32> {
        let line: RawFd = with.to_str()?.parse().ok()?;
        if line < 0 {
            return None;
        }
        Some(become_cli(line, cli))
    }

    /// Tells the watcher at the other end of the inherited descriptor `line` this process's pid,
    /// then becomes the CLI.
    #[cfg(not(target_os = "linux"))]
    fn become_cli(line: RawFd, cli: &[OsString]) -> i32 {
        let told = OpenOptions::new()
            .write(true)
            .open(format!("/dev/fd/{line}"))
            .and_then(|mut line| writeln!(line, "{}", std::process::id()))
            .and_then(|()| Ok(close(line)?));
        let error = match (told, cli) {
            (Ok(()), [program, args @ ..]) => Command::new(program).args(args).exec(),
            (Ok(()), []) => io::Error::from_raw_os_error(Errno::EINVAL as i32),
            (Err(error), _) => error,
        };
        let program = cli.first().map(PathBuf::from).unwrap_or_default();
        eprintln!(
            "harness-switch: cannot start {}: {error}",
            program.display()
        );
        NOT_STARTED
    }

    #[cfg(target_os = "linux")]
    #[derive(Clone, Copy)]
    enum ExecMode {
        /// Matches `Command::spawn` on Unix: searches `PATH` via `execv` and propagates `ENOEXEC`
        /// directly without falling back to `/bin/sh`.
        Direct,
        /// Matches observed `Command::exec` behavior: uses `execvp` (with `/bin/sh` fallback).
        ShellFallback,
    }

    /// Sentinel byte written by Linux `become_cli` after reopening the exec-status pipe with
    /// `FD_CLOEXEC`. Seeing 0 bytes on the pipe therefore means the shim failed before `exec`.
    #[cfg(target_os = "linux")]
    const EXEC_READY: u8 = 0;

    #[cfg(target_os = "linux")]
    fn ends_with_us(check: &Command, clear_env: bool, err_fd: RawFd, mode: ExecMode) -> Command {
        // The program that runs now, also when an update has replaced its file.
        let exe = Path::new("/proc/self/exe");
        let with = match mode {
            ExecMode::Direct => format!("{}:{err_fd}", std::process::id()),
            ExecMode::ShellFallback => format!("{}:{err_fd}:sh", std::process::id()),
        };
        through(exe, BECOME, &with, check, clear_env)
    }

    #[cfg(target_os = "linux")]
    fn read_exec_error(err_read: OwnedFd) -> io::Result<Option<io::Error>> {
        let mut file = File::from(err_read);
        let mut buf = [0u8; 5];
        let mut filled = 0;
        while filled < buf.len() {
            match file.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(err),
            }
        }
        match filled {
            1 if buf[0] == EXEC_READY => Ok(None),
            5 if buf[0] == EXEC_READY => {
                let errno = i32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]);
                Ok(Some(io::Error::from_raw_os_error(errno)))
            }
            0 => Ok(Some(io::Error::other(
                "child failed before exec (status pipe unavailable)",
            ))),
            _ => Ok(Some(io::Error::other("incomplete exec error status"))),
        }
    }

    #[cfg(target_os = "linux")]
    pub fn try_become_cli(with: &OsStr, cli: &[OsString]) -> Option<i32> {
        let mut parts = with.to_str()?.split(':');
        let parent: u32 = parts.next()?.parse().ok()?;
        let err_fd: RawFd = parts.next()?.parse().ok()?;
        let mode = match parts.next() {
            None => ExecMode::Direct,
            Some("sh") if parts.next().is_none() => ExecMode::ShellFallback,
            Some(_) => return None,
        };
        if err_fd < 0 {
            return None;
        }
        Some(become_cli(parent, err_fd, mode, cli))
    }

    /// Has the system kill this process once the wrapper `parent` is gone, then becomes the CLI.
    #[cfg(target_os = "linux")]
    fn become_cli(parent: u32, err_fd: RawFd, mode: ExecMode, cli: &[OsString]) -> i32 {
        let bound = nix::sys::prctl::set_pdeathsig(Signal::SIGKILL);
        // The signal does not come for a parent that was gone before.
        if parent_id() != parent {
            let _ = close(err_fd);
            return 1;
        }
        let opened = OpenOptions::new()
            .write(true)
            .custom_flags(OFlag::O_NONBLOCK.bits())
            .open(format!("/proc/self/fd/{err_fd}"))
            .and_then(|file| {
                fcntl(&file, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC)).map_err(io::Error::from)?;
                Ok(file)
            });
        let _ = close(err_fd);
        let Ok(mut report) = opened else {
            // Leaving the pipe closed with zero bytes tells the parent that setup failed before exec.
            return NOT_STARTED;
        };
        if report.write_all(&[EXEC_READY]).is_err() {
            return NOT_STARTED;
        }
        let error = match (bound.map_err(io::Error::from), cli, mode) {
            (Ok(()), [program, args @ ..], ExecMode::Direct) => exec_direct(program, args),
            (Ok(()), [program, args @ ..], ExecMode::ShellFallback) => {
                Command::new(program).args(args).exec()
            }
            (Ok(()), [], _) => io::Error::from_raw_os_error(Errno::EINVAL as i32),
            (Err(error), _, _) => error,
        };
        let errno = error.raw_os_error().unwrap_or(Errno::EINVAL as i32);
        let _ = report.write_all(&errno.to_be_bytes());
        NOT_STARTED
    }

    /// Becomes `program` as `Command::spawn` would start it: with the default `SIGPIPE`, and without
    /// the `/bin/sh` fallback of `execvp`. `docs/internals/01_architecture.md` lists the `PATH` rules.
    #[cfg(target_os = "linux")]
    fn exec_direct(program: &OsStr, args: &[OsString]) -> io::Error {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let to_cstring = |value: &OsStr| {
            CString::new(value.as_bytes())
                .map_err(|_| io::Error::from_raw_os_error(Errno::EINVAL as i32))
        };
        let prog_bytes = program.as_bytes();
        if prog_bytes.is_empty() {
            return io::Error::from_raw_os_error(Errno::ENOENT as i32);
        }
        let c_prog = match to_cstring(program) {
            Ok(c) => c,
            Err(error) => return error,
        };
        let mut c_args = Vec::with_capacity(1 + args.len());
        c_args.push(c_prog.clone());
        for arg in args {
            match to_cstring(arg) {
                Ok(c) => c_args.push(c),
                Err(error) => return error,
            }
        }

        // Rust ignores SIGPIPE from the start, and exec passes that on. A caught signal it resets.
        if let Err(error) = signal_hook::flag::register(Signal::SIGPIPE as i32, Arc::default()) {
            return error;
        }

        if prog_bytes.contains(&b'/') {
            return match nix::unistd::execv(&c_prog, &c_args) {
                Ok(never) => match never {},
                Err(errno) => io::Error::from_raw_os_error(errno as i32),
            };
        }

        let path_var = std::env::var_os("PATH");
        let path_bytes: &[u8] = match &path_var {
            Some(val) => val.as_bytes(),
            None if cfg!(target_env = "musl") => b"/usr/local/bin:/bin:/usr/bin",
            None => b"/bin:/usr/bin",
        };

        let mut seen_eacces = false;
        let mut skipped = Errno::ENOENT;
        for dir in path_bytes.split(|&byte| byte == b':') {
            let mut candidate = Vec::with_capacity(dir.len() + 1 + prog_bytes.len());
            if dir.is_empty() {
                candidate.extend_from_slice(prog_bytes);
            } else {
                candidate.extend_from_slice(dir);
                if !dir.ends_with(b"/") {
                    candidate.push(b'/');
                }
                candidate.extend_from_slice(prog_bytes);
            }
            let Ok(c_candidate) = CString::new(candidate) else {
                continue;
            };
            match nix::unistd::execv(&c_candidate, &c_args) {
                Ok(never) => match never {},
                Err(Errno::ENAMETOOLONG) => {}
                Err(Errno::EACCES) => seen_eacces = true,
                Err(
                    errno @ (Errno::ENOENT
                    | Errno::ENOTDIR
                    | Errno::ESTALE
                    | Errno::ENODEV
                    | Errno::ETIMEDOUT),
                ) => skipped = errno,
                Err(other) => return io::Error::from_raw_os_error(other as i32),
            }
        }
        let errno = if seen_eacces { Errno::EACCES } else { skipped };
        io::Error::from_raw_os_error(errno as i32)
    }

    #[cfg(test)]
    pub(super) fn make_locked_handle_for_test() -> (SignalHandle, Arc<Mutex<Option<Pid>>>) {
        let locked = Arc::new(Mutex::new(Some(Pid::from_raw(1))));
        (SignalHandle::LockedPid(Arc::clone(&locked)), locked)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[cfg(target_os = "linux")]
        #[test]
        fn nobody_has_the_pid_of_a_cli_whose_end_was_taken() {
            let mut sleep = Command::new("/bin/sleep");
            sleep.arg("60");
            for locked in [true, false] {
                let start = if locked {
                    OwnedChild::spawn_locked_for_test
                } else {
                    OwnedChild::spawn_direct
                };
                let spawn = || start(&sleep, StdioConfig::inherit(), None).expect("a CLI");
                let mut witness = Witness {
                    process: Some(spawn()),
                    notes: Arc::default(),
                };
                let mut cli = spawn();
                // As the thread has it that passes signals on.
                let handle = cli.handle.clone();
                let pid = Pid::from_raw(i32::try_from(cli.pid()).expect("a pid"));
                assert_eq!(cli.news(false, &mut witness), Ok(WaitStatus::StillAlive));
                assert!(handle.send(Signal::SIGSTOP));
                let stopped = WaitStatus::Stopped(pid, Signal::SIGSTOP);
                assert_eq!(cli.news(true, &mut witness), Ok(stopped));
                assert!(handle.send(Signal::SIGKILL) && witness.process.is_some());
                let killed = WaitStatus::Signaled(pid, Signal::SIGKILL, false);
                assert_eq!(cli.news(true, &mut witness), Ok(killed));
                assert!(cli.reaped && witness.process.is_none());
                assert!(!handle.send(Signal::SIGTERM));
                let status = cli.wait().expect("its status is kept");
                assert_eq!(status.signal(), Some(Signal::SIGKILL as i32));
            }
        }

        /// Between the look that sees a stop and the step that takes it, the CLI can end.
        #[cfg(target_os = "linux")]
        #[test]
        fn a_cli_that_ends_after_its_stop_was_seen_keeps_its_pid_until_the_witness_is_gone() {
            let mut sleep = Command::new("/bin/sleep");
            sleep.arg("60");
            for (locked, went_on) in [(true, false), (true, true), (false, false), (false, true)] {
                let start = if locked {
                    OwnedChild::spawn_locked_for_test
                } else {
                    OwnedChild::spawn_direct
                };
                let spawn = || start(&sleep, StdioConfig::inherit(), None).expect("a CLI");
                let mut witness = Witness {
                    process: Some(spawn()),
                    notes: Arc::default(),
                };
                let mut cli = spawn();
                let handle = cli.handle.clone();
                let pid = Pid::from_raw(i32::try_from(cli.pid()).expect("a pid"));
                assert!(handle.send(Signal::SIGSTOP));
                let mut seen = look_ahead(pid, true);
                assert_eq!(seen, Ok(WaitStatus::Stopped(pid, Signal::SIGSTOP)));
                if went_on {
                    assert_eq!(cli.take(pid, seen, &mut witness), seen);
                    assert!(handle.send(Signal::SIGCONT));
                    seen = look_ahead(pid, true);
                    assert_eq!(seen, Ok(WaitStatus::Continued(pid)));
                }
                assert!(handle.send(Signal::SIGKILL));
                wait_ended(pid).expect("it ended");

                let taken = cli.take(pid, seen, &mut witness);
                assert!(!cli.reaped, "locked: {locked}, {seen:?}, took {taken:?}");
                assert_eq!(taken, Ok(WaitStatus::StillAlive));
                assert!(witness.process.is_some());
                let killed = WaitStatus::Signaled(pid, Signal::SIGKILL, false);
                assert_eq!(cli.news(true, &mut witness), Ok(killed));
                assert!(cli.reaped && witness.process.is_none());
            }
        }

        #[test]
        #[allow(clippy::disallowed_methods)]
        fn a_shell_finds_the_signals_that_our_caller_ignores() {
            const IGNORING: &str = "HARNESS_SWITCH_TEST_IGNORING";
            let signals = [&FORWARDED[..], &OTHERS].concat();
            if std::env::var_os(IGNORING).is_some() {
                let found = ignored_by_a_shell(&signals);
                assert_eq!(found, ignored(&signals));
                assert!(found.contains(&Signal::SIGHUP) && found.contains(&Signal::SIGUSR2));
                assert!(!found.contains(&Signal::SIGTERM));
                return;
            }
            // Only another program can start us with signals ignored.
            let test = std::thread::current().name().expect("name").to_owned();
            let output = Command::new("/bin/sh")
                .args(["-c", "trap '' HUP USR2; exec \"$0\" --exact \"$1\""])
                .arg(std::env::current_exe().expect("test program"))
                .arg(test)
                .env(IGNORING, "1")
                .output()
                .expect("run this test again");
            let said = String::from_utf8_lossy(&output.stdout);
            assert!(said.contains("1 passed"), "{said}");
        }
    }
}

#[cfg(not(unix))]
mod imp {
    use std::fs::File;
    use std::io::{self, Write};
    use std::os::windows::io::AsHandle;
    use std::os::windows::process::ExitStatusExt;
    use std::path::PathBuf;
    use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus};
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
    use std::time::Duration;

    use super::{StdioConfig, apply_stdio, copy_command};

    const POLL: Duration = Duration::from_millis(20);
    /// What a child's stdin pipe holds.
    const PIPE: usize = 64 * 1024;

    pub fn exit_code(status: ExitStatus) -> i32 {
        status.code().unwrap_or(1)
    }

    pub struct SignalForwarder;

    impl SignalForwarder {
        pub fn start_standard() -> Self {
            Self
        }

        pub fn signalled(&self) -> Arc<AtomicBool> {
            Arc::default()
        }
    }

    pub struct OwnedChild {
        child: Child,
        reaped: bool,
        status: Option<ExitStatus>,
    }

    impl OwnedChild {
        #[allow(clippy::disallowed_methods)]
        pub fn spawn(
            command: &Command,
            stdio: StdioConfig,
            clear_env: bool,
            _forwarder: Option<&SignalForwarder>,
        ) -> io::Result<Self> {
            let mut cmd = copy_command(command, clear_env);
            apply_stdio(&mut cmd, stdio);
            let child = cmd.spawn()?;
            Ok(Self {
                child,
                reaped: false,
                status: None,
            })
        }

        #[cfg(test)]
        pub fn spawn_direct(
            command: &Command,
            stdio: StdioConfig,
            forwarder: Option<&SignalForwarder>,
        ) -> io::Result<Self> {
            Self::spawn(command, stdio, false, forwarder)
        }

        pub fn take_stdin(&mut self) -> Option<ChildStdin> {
            self.child.stdin.take()
        }

        pub fn take_stdout(&mut self) -> Option<ChildStdout> {
            self.child.stdout.take()
        }

        pub fn take_stderr(&mut self) -> Option<ChildStderr> {
            self.child.stderr.take()
        }

        #[allow(clippy::disallowed_methods)]
        pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
            if self.reaped {
                return Ok(self.status);
            }
            let result = self.child.try_wait();
            match result {
                Ok(Some(status)) => {
                    self.reaped = true;
                    self.status = Some(status);
                    Ok(Some(status))
                }
                Ok(None) => Ok(None),
                Err(err) => Err(err),
            }
        }

        #[allow(clippy::disallowed_methods)]
        pub fn terminate(&mut self) {
            if self.reaped {
                return;
            }
            let _ = self.child.kill();
            let result = self.child.wait();
            self.reaped = true;
            if let Ok(status) = result {
                self.status = Some(status);
            }
        }

        #[allow(clippy::disallowed_methods)]
        pub fn wait(&mut self) -> io::Result<ExitStatus> {
            if self.reaped {
                return self
                    .status
                    .ok_or_else(|| io::Error::other("child status unavailable"));
            }
            let result = self.child.wait();
            self.reaped = true;
            if let Ok(status) = result {
                self.status = Some(status);
            }
            result
        }
    }

    impl Drop for OwnedChild {
        fn drop(&mut self) {
            if !self.reaped {
                self.terminate();
            }
        }
    }

    /// Windows has no write that gives up when the pipe is full, so each one waits on a thread of
    /// its own. When a process the child left behind holds its stdin, a write under way ends only
    /// once that process reads on or exits.
    pub struct Input {
        jobs: Sender<Job>,
        writes: Mutex<Writes>,
    }

    enum Job {
        Write(Vec<u8>),
        /// Waits until the child has read everything.
        Drain,
    }

    struct Writes {
        reports: Receiver<io::Result<usize>>,
        under_way: bool,
        report: Option<io::Result<usize>>,
        /// At most how much of what was written the child has yet to read.
        unread: usize,
    }

    impl Input {
        pub fn new(mut stdin: ChildStdin) -> io::Result<Self> {
            let (jobs, queue) = mpsc::channel();
            let (reporter, reports) = mpsc::channel();
            let pipe = File::from(stdin.as_handle().try_clone_to_owned()?);
            std::thread::spawn(move || {
                for job in queue {
                    let held = held_by_a_test(&job);
                    let report = match job {
                        Job::Write(piece) => stdin.write_all(&piece).map(|()| piece.len()),
                        Job::Drain => pipe.sync_data().map(|()| 0),
                    };
                    while held.as_ref().is_some_and(|held| held.exists()) {
                        std::thread::sleep(POLL);
                    }
                    let _ = reporter.send(report);
                }
            });
            Ok(Self {
                jobs,
                writes: Mutex::new(Writes {
                    reports,
                    under_way: false,
                    report: None,
                    unread: 0,
                }),
            })
        }

        fn writes(&self) -> MutexGuard<'_, Writes> {
            self.writes.lock().unwrap_or_else(PoisonError::into_inner)
        }

        /// Starts a job, or takes the report of the one under way once it has ended.
        fn run(&self, writes: &mut Writes, job: impl FnOnce() -> Job) -> io::Result<usize> {
            if !writes.under_way {
                let sent = self.jobs.send(job());
                sent.map_err(|_| io::ErrorKind::BrokenPipe)?;
            }
            let report = writes
                .report
                .take()
                .or_else(|| writes.reports.try_recv().ok());
            writes.under_way = report.is_none();
            report.unwrap_or_else(|| Err(io::ErrorKind::WouldBlock.into()))
        }

        /// Starts to write `bytes`, or says how much of them the write under way took once it has ended.
        pub fn write(&self, bytes: &[u8]) -> io::Result<usize> {
            let mut writes = self.writes();
            let piece = || Job::Write(bytes[..bytes.len().min(PIPE)].to_vec());
            let written = self.run(&mut writes, piece)?;
            writes.unread += written;
            Ok(written)
        }

        /// Fails with `WouldBlock` while a write of one more byte might have to wait.
        pub fn room_for_one(&self) -> io::Result<()> {
            let mut writes = self.writes();
            if writes.unread >= PIPE {
                self.run(&mut writes, || Job::Drain)?;
                writes.unread = 0;
            }
            Ok(())
        }

        pub fn wait_for_room(&self) {
            let mut writes = self.writes();
            if writes.under_way && writes.report.is_none() {
                writes.report = writes.reports.recv_timeout(POLL).ok();
            }
        }

        /// Whether the write under way got through, or `None` while nobody can tell. The child can
        /// have the bytes long before their write reports that, so a report that is not there after
        /// `wait` proves nothing.
        pub fn landed(&self, wait: Duration) -> Option<bool> {
            let mut writes = self.writes();
            if !writes.under_way || writes.unread >= PIPE {
                return Some(false);
            }
            if writes.report.is_none() {
                writes.report = writes.reports.recv_timeout(wait).ok();
            }
            writes.report.as_ref().map(io::Result::is_ok)
        }
    }

    /// The file that holds back the report of this write of a line's last byte while it exists.
    /// Only the tests of a debug build name one: nothing else makes a report late every time.
    fn held_by_a_test(job: &Job) -> Option<PathBuf> {
        if !cfg!(debug_assertions) || !matches!(job, Job::Write(piece) if piece.len() == 1) {
            return None;
        }
        let held = std::env::var_os("HARNESS_SWITCH_TEST_HELD_REPORT")?;
        Some(PathBuf::from(held)).filter(|held| held.exists())
    }

    /// Windows cannot replace a process, so the caller never had the CLI's own, and ending it ends no CLI.
    pub struct StandIn;

    impl StandIn {
        pub fn start() -> io::Result<Self> {
            Ok(Self)
        }

        pub fn spawn(
            self,
            cli: &Command,
            stdio: StdioConfig,
            forwarder: &SignalForwarder,
        ) -> io::Result<OwnedChild> {
            OwnedChild::spawn(cli, stdio, false, Some(forwarder))
        }
    }

    pub fn end_as(cli: ExitStatus) -> i32 {
        exit_code(cli)
    }

    /// Ctrl-C and Ctrl-Break reach every process on the console; the handler keeps this one alive for the child.
    pub fn run_in_foreground(command: &Command, started: impl FnOnce()) -> io::Result<ExitStatus> {
        let _ = ctrlc::set_handler(|| {});
        let mut child = OwnedChild::spawn(command, StdioConfig::inherit(), false, None)?;
        started();
        Ok(child.wait().unwrap_or_else(|_| ExitStatus::from_raw(1)))
    }

    /// Windows has no signals to note.
    pub fn witness() -> i32 {
        0
    }
}

#[cfg(all(test, unix, not(target_os = "linux")))]
mod tests {
    use super::*;

    /// As when a signal ends the CLI's process before it could tell the watcher its pid.
    #[test]
    fn a_stand_in_that_never_learned_a_pid_lets_go() {
        let stand_in = StandIn::start().expect("watcher");
        let (done, released) = mpsc::channel();
        std::thread::spawn(move || {
            stand_in.0.let_go();
            let _ = done.send(());
        });
        let released = released.recv_timeout(Duration::from_secs(5));
        released.expect("the watcher still waits");
    }
}

#[cfg(all(test, unix))]
mod owner_tests {
    use super::*;

    /// A caller reaps the child once disarm returns, so disarm must wait for any locked send under way.
    #[test]
    fn a_locked_handle_is_not_disarmed_while_a_signal_is_under_way() {
        let (handle, locked) = imp::make_locked_handle_for_test();
        let under_way = locked.lock().expect("lock");
        let (done, disarmed) = mpsc::channel();
        std::thread::spawn(move || {
            handle.disarm();
            let _ = done.send(());
        });
        let early = disarmed.recv_timeout(Duration::from_millis(200));
        assert_eq!(early, Err(RecvTimeoutError::Timeout));
        drop(under_way);
        disarmed
            .recv_timeout(Duration::from_secs(5))
            .expect("disarmed once the signal is out");
        assert!(locked.lock().expect("lock").is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_owned_child_uses_pidfd_and_disarms_before_reap() {
        let pidfd_supported = !matches!(
            rustix::process::pidfd_open(
                rustix::process::getpid(),
                rustix::process::PidfdFlags::empty()
            ),
            Err(rustix::io::Errno::NOSYS)
        );
        let forwarder = SignalForwarder::start();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "read -r line; exit 0"]);
        let mut child =
            OwnedChild::spawn_direct(&cmd, StdioConfig::piped_inout(), Some(&forwarder))
                .expect("spawn shell");
        if pidfd_supported {
            assert!(
                child.uses_pidfd(),
                "Linux child must bind a kernel pidfd when pidfd_open is supported"
            );
        } else {
            assert!(
                !child.uses_pidfd(),
                "Linux child should use the locked-PID fallback when pidfd_open returns ENOSYS"
            );
        }
        assert!(forwarder.has_target());
        let stdin = child.take_stdin();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(stdin);
        });
        let status = child.wait().expect("wait");
        releaser.join().expect("releaser");
        assert!(status.success());
        assert!(!forwarder.has_target());
        // Second wait and terminate are idempotent no-ops.
        child.terminate();
        assert_eq!(child.wait().expect("cached wait").code(), Some(0));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_locked_pid_fallback_forwards_and_disarms_before_reap() {
        let forwarder = SignalForwarder::start();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "read -r line; exit 0"]);
        let mut child = OwnedChild(
            imp::OwnedChild::spawn_locked_for_test(
                &cmd,
                StdioConfig::piped_inout(),
                Some(&forwarder.0),
            )
            .expect("spawn locked fallback child"),
        );
        assert!(!child.uses_pidfd());
        assert!(forwarder.has_target());
        assert_eq!(child.try_wait().expect("running"), None);
        let stdin = child.take_stdin();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(stdin);
        });
        let status = child.wait().expect("wait");
        releaser.join().expect("releaser");
        assert!(status.success());
        assert!(!forwarder.has_target());
        child.terminate();
        assert_eq!(child.wait().expect("cached wait").code(), Some(0));
    }

    #[test]
    fn signal_forwarder_delivers_pending_signal_across_target_replacement() {
        use nix::sys::signal::Signal;
        use std::os::unix::process::ExitStatusExt;

        let forwarder =
            SignalForwarder(imp::SignalForwarder::start_manual_for_test(Signal::SIGTERM));
        let mut cmd_a = Command::new("sh");
        cmd_a.args(["-c", "read -r line; exit 0"]);
        let mut child_a =
            OwnedChild::spawn_direct(&cmd_a, StdioConfig::piped_inout(), Some(&forwarder))
                .expect("spawn child A");

        let mut cmd_b = Command::new("sh");
        cmd_b.args(["-c", "exec sleep 60"]);
        let mut child_b = OwnedChild::spawn_direct(&cmd_b, StdioConfig::piped_inout(), None)
            .expect("spawn child B");

        // Detach A (as switch does before stopping A), queue SIGTERM while no target is active,
        // confirm the flag is not swallowed, then attach B and confirm B receives SIGTERM.
        child_a.0.detach_forwarder_for_test();
        forwarder.0.queue_for_test();
        std::thread::sleep(Duration::from_millis(60));
        assert!(
            forwarder.0.pending_for_test(),
            "pending signal must wait while no target is attached"
        );
        child_b.0.attach_forwarder(&forwarder.0);

        let status_b = child_b.wait().expect("wait child B");
        assert_eq!(
            status_b.signal(),
            Some(Signal::SIGTERM as i32),
            "replacement child B must receive pending SIGTERM, got {status_b:?}"
        );
        drop(child_a.take_stdin());
        assert!(
            child_a.wait().expect("wait child A").success(),
            "detached child A must remain unaffected"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn poll_pidfd_respects_deadline_under_repeated_eintr() {
        use std::sync::atomic::Ordering;

        let mut cmd = Command::new("sh");
        cmd.args(["-c", "exec sleep 60"]);
        let mut child =
            OwnedChild::spawn_direct(&cmd, StdioConfig::piped_inout(), None).expect("spawn sleep");
        if !child.uses_pidfd() {
            child.terminate();
            return;
        }
        // Repeatedly spawn short-lived children so handled SIGCHLD interrupts poll() with EINTR.
        let stop = Arc::new(AtomicBool::new(false));
        let interrupter_stop = Arc::clone(&stop);
        let interrupter = std::thread::spawn(move || {
            let mut tick = Command::new("true");
            while !interrupter_stop.load(Ordering::Relaxed) {
                if let Ok(mut helper) = OwnedChild::spawn_direct(
                    &tick,
                    StdioConfig {
                        stdin: Stdio::null(),
                        stdout: Stdio::null(),
                        stderr: Stdio::null(),
                    },
                    None,
                ) {
                    let _ = helper.wait();
                }
                std::thread::sleep(Duration::from_millis(15));
                tick = Command::new("true");
            }
        });

        let started = Instant::now();
        let deadline = started + Duration::from_millis(150);
        let result = imp::poll_pidfd_for_test(&child.0, deadline).expect("pidfd available");
        let elapsed = started.elapsed();

        stop.store(true, Ordering::Relaxed);
        let _ = interrupter.join();
        child.terminate();

        assert_eq!(result, Ok(false), "sleeping child should time out");
        assert!(
            elapsed < Duration::from_millis(600),
            "poll_pidfd exceeded grace deadline under repeated EINTR: {elapsed:?}"
        );
    }
}
