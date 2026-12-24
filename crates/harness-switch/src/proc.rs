//! The parts of child-process handling that differ between Unix and Windows.

use std::io::{self, Read, Write};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Exit code to report for a child that ended: its own code, or 128 plus the signal that killed it.
pub fn exit_code(status: ExitStatus) -> i32 {
    imp::exit_code(status)
}

/// Stops a child and waits for it. Unix asks first with SIGTERM and kills after three seconds; Windows kills at once.
pub fn terminate(child: &mut Child) {
    imp::terminate(child);
}

/// The write end of a child's stdin, for one thread that writes. `write` takes what fits now and never waits for the
/// child; `wait_for_room` waits a moment. Dropping it closes the child's stdin.
pub use imp::Input;

#[derive(Default)]
pub struct Output {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Runs `command` with no stdin and returns its stdout, or `None` when it cannot start, fails to finish within `wait` (it is
/// stopped then), or leaves its stdout open after it exits.
pub fn stdout_within(command: &mut Command, wait: Duration) -> Option<Vec<u8>> {
    ask(command, "", wait, |_| true).map(|output| output.stdout)
}

/// As [`stdout_within`], with stderr too, for a command that gets `stdin`. That one can end when its stdin closes, before it
/// has answered, so its stdin stays open until the output is `answered`. It is stopped then.
pub fn ask(
    command: &mut Command,
    stdin: &str,
    wait: Duration,
    answered: impl Fn(&Output) -> bool,
) -> Option<Output> {
    const POLL: Duration = Duration::from_millis(20);
    const DRAIN: Duration = Duration::from_secs(2);
    let asks = !stdin.is_empty();
    let mut child = command
        .stdin(if asks { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let mut input = child.stdin.take();
    if let Some(input) = &mut input {
        // A child that ended already has said why.
        let _ = input.write_all(stdin.as_bytes());
    }
    let (tx, pieces) = mpsc::channel();
    read_into(child.stdout.take()?, tx.clone(), Piece::Stdout);
    read_into(child.stderr.take()?, tx, Piece::Stderr);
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
            terminate(&mut child);
            return Some(output);
        }
        if !exited && !matches!(child.try_wait(), Ok(None)) {
            exited = true;
            deadline = Instant::now() + DRAIN;
        }
        if Instant::now() >= deadline {
            if !exited {
                terminate(&mut child);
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

/// The pid of the child that termination signals are forwarded to, or `None` while there is none. A signal goes out only
/// under this lock, and the pid leaves it before the child is reaped, so no signal reaches a later process with that pid.
#[derive(Default)]
pub struct Target(Mutex<Option<u32>>);

impl Target {
    fn pid(&self) -> MutexGuard<'_, Option<u32>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set(&self, child: &Child) {
        *self.pid() = Some(child.id());
    }

    /// Comes before the child is stopped, because that reaps it.
    pub fn clear(&self) {
        *self.pid() = None;
    }

    pub fn is_set(&self) -> bool {
        self.pid().is_some()
    }

    /// Waits until the child has ended, with signals forwarded until then. `Child::wait` still has its status.
    pub fn wait_until_ended(&self, child: &mut Child) {
        const POLL: Duration = Duration::from_millis(20);
        if imp::wait_unreaped(child) {
            return self.clear();
        }
        // Each look can reap it, so none may overlap a signal.
        loop {
            let mut pid = self.pid();
            if !matches!(child.try_wait(), Ok(None)) {
                *pid = None;
                return;
            }
            drop(pid);
            std::thread::sleep(POLL);
        }
    }
}

/// Forwards termination signals to `target`. The flag is true once one came. It also has ended children keep their pid
/// until they are reaped, so without a `StandIn` it comes before the child starts. A no-op on Windows, where the child
/// shares our console group.
pub fn forward_signals(target: Arc<Target>) -> Arc<AtomicBool> {
    imp::forward_signals(target)
}

/// Stands in for a CLI that the caller takes this process for: what ends one of the two ends the other the same way.
/// `start` comes before the CLI, so a failure leaves the choice to run it some other way.
pub use imp::StandIn;

/// Ends this process by the signal that ended the CLI, or returns the exit code to use.
pub fn end_as(cli: ExitStatus) -> i32 {
    imp::end_as(cli)
}

/// The first argument of a start that is to become a CLI. Only `StandIn` and `ends_with_us` start one.
#[cfg(unix)]
pub const BECOME: &str = "__become";
#[cfg(unix)]
pub use imp::become_cli;

/// The start of `check` through `become_cli`, so that it ends when this process does, even by SIGKILL. The thread that
/// starts it has to wait for it, because the check ends with that thread. Its stdio and folder are the caller's to set.
/// Only Linux can do that, so elsewhere this is `check` itself.
pub fn ends_with_us(check: Command) -> Command {
    #[cfg(target_os = "linux")]
    let check = imp::ends_with_us(&check);
    check
}

/// Runs a child that shares our terminal and returns its exit code, or the error of a start that failed. Ctrl-C already
/// reaches the whole foreground group, so it only keeps this process alive; a termination signal is passed on.
pub fn run_in_foreground(command: &mut Command) -> io::Result<i32> {
    imp::run_in_foreground(command)
}

#[cfg(unix)]
mod imp {
    use std::ffi::OsString;
    #[cfg(not(target_os = "linux"))]
    use std::fs::OpenOptions;
    use std::io::{self, Write};
    use std::os::fd::AsFd;
    #[cfg(not(target_os = "linux"))]
    use std::os::fd::{AsRawFd, RawFd};
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::path::{Path, PathBuf};
    #[cfg(not(target_os = "linux"))]
    use std::process::Stdio;
    use std::process::{Child, ChildStdin, Command, ExitStatus};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    #[cfg(not(target_os = "linux"))]
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use nix::errno::Errno;
    #[cfg(not(target_os = "linux"))]
    use nix::fcntl::FdFlag;
    use nix::fcntl::{FcntlArg, OFlag, fcntl};
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;
    #[cfg(not(target_os = "linux"))]
    use nix::unistd::close;

    use super::{BECOME, Target};

    const GRACE: Duration = Duration::from_secs(3);
    const POLL: Duration = Duration::from_millis(20);
    const FORWARDED: [Signal; 4] = [
        Signal::SIGINT,
        Signal::SIGTERM,
        Signal::SIGHUP,
        Signal::SIGQUIT,
    ];

    pub fn exit_code(status: ExitStatus) -> i32 {
        status
            .code()
            .or_else(|| status.signal().map(|signal| 128 + signal))
            .unwrap_or(1)
    }

    fn send(pid: u32, signal: Signal) {
        if let Ok(raw) = i32::try_from(pid) {
            let _ = kill(Pid::from_raw(raw), signal);
        }
    }

    pub fn terminate(child: &mut Child) {
        // Once a child is reaped, its pid can be another process's.
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        send(child.id(), Signal::SIGTERM);
        let deadline = Instant::now() + GRACE;
        while Instant::now() < deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(POLL);
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    /// Waits until the child has ended and leaves it unreaped. Returns false when the system cannot do that.
    pub fn wait_unreaped(child: &Child) -> bool {
        wait_ended(child.id()).is_ok()
    }

    fn wait_ended(pid: u32) -> nix::Result<()> {
        let pid = i32::try_from(pid).map_err(|_| Errno::EINVAL)?;
        loop {
            match ended(pid) {
                Err(Errno::EINTR) => {}
                ended => return ended,
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn ended(pid: i32) -> nix::Result<()> {
        use nix::sys::wait::{Id, WaitPidFlag, waitid};
        let flags = WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT;
        waitid(Id::Pid(Pid::from_raw(pid)), flags).map(drop)
    }

    /// nix has no `waitid` for macOS.
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn ended(pid: i32) -> nix::Result<()> {
        use nix::sys::event::{EvFlags, EventFilter, FilterFlag, KEvent, Kqueue};
        let pid = usize::try_from(pid).map_err(|_| Errno::EINVAL)?;
        let exit = KEvent::new(
            pid,
            EventFilter::EVFILT_PROC,
            EvFlags::EV_ADD | EvFlags::EV_ONESHOT,
            FilterFlag::NOTE_EXIT,
            0,
            0,
        );
        let mut event = [exit];
        Kqueue::new()?.kevent(&[exit], &mut event, None)?;
        let [event] = event;
        if !event.flags().contains(EvFlags::EV_ERROR) {
            return Ok(());
        }
        match i32::try_from(event.data()).map(Errno::from_raw) {
            // It had ended already.
            Ok(Errno::ESRCH) => Ok(()),
            error => Err(error.unwrap_or(Errno::EINVAL)),
        }
    }

    pub struct Input(ChildStdin);

    impl Input {
        pub fn new(stdin: ChildStdin) -> io::Result<Self> {
            // The flag belongs to this end of the pipe only, so the child still reads as before.
            let flags = OFlag::from_bits_retain(fcntl(&stdin, FcntlArg::F_GETFL)?);
            fcntl(&stdin, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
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

    pub fn run_in_foreground(command: &mut Command) -> io::Result<i32> {
        keep_ended_children()?;
        let mut child = command.spawn()?;
        let swallowed = Arc::new(AtomicBool::new(false));
        for signal in [Signal::SIGINT, Signal::SIGQUIT] {
            let _ = signal_hook::flag::register(signal as i32, Arc::clone(&swallowed));
        }
        let target = Arc::new(Target::default());
        target.set(&child);
        forward(Arc::clone(&target), &[Signal::SIGTERM, Signal::SIGHUP]);
        target.wait_until_ended(&mut child);
        Ok(child.wait().map_or(1, exit_code))
    }

    /// Reads the CLI's pid, then a line that says the CLI has ended. Its input ends without that line when this process is
    /// killed: SIGKILL leaves this process no time to act itself.
    #[cfg(not(target_os = "linux"))]
    const WATCH: &str = r#"read -r pid && ! read -r ended && kill -9 "$pid""#;

    /// The start of `cli` through this program at `exe`, which `run` tells with `mode` and `with` what to do first.
    fn through(exe: &Path, mode: &str, with: &str, cli: &Command) -> Command {
        let mut command = Command::new(exe);
        command
            .arg0(env!("CARGO_PKG_NAME"))
            .args([mode, with])
            .arg(cli.get_program())
            .args(cli.get_args());
        for (name, value) in cli.get_envs() {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
        command
    }

    /// With SIGCHLD ignored, which a caller can pass on, the system reaps each child as it ends: its pid is free at once
    /// and its status lost. Any handler ends that.
    fn keep_ended_children() -> io::Result<()> {
        signal_hook::flag::register(Signal::SIGCHLD as i32, Arc::default()).map(drop)
    }

    /// The kernel ends the CLI with this process. It knows the CLI itself, not its pid, so there is nothing to let go of.
    #[cfg(target_os = "linux")]
    pub struct StandIn;

    #[cfg(target_os = "linux")]
    impl StandIn {
        pub fn start() -> io::Result<Self> {
            keep_ended_children().map(|()| Self)
        }

        /// The caller sets its stdio, starts it from the thread that waits for it, and ends with that thread.
        pub fn command(&self, cli: Command) -> io::Result<Command> {
            Ok(ends_with_us(&cli))
        }

        pub fn follow(self, _cli: &Child) -> Self {
            self
        }

        pub fn release(self) {}
    }

    #[cfg(not(target_os = "linux"))]
    pub struct StandIn {
        watcher: Child,
        line: ChildStdin,
    }

    /// A stand-in whose watcher lets go by itself once the CLI has ended.
    #[cfg(not(target_os = "linux"))]
    pub struct Following(JoinHandle<()>);

    #[cfg(not(target_os = "linux"))]
    impl StandIn {
        pub fn start() -> io::Result<Self> {
            keep_ended_children()?;
            // In a group of its own, so that a signal to the caller's group does not end it first.
            let mut watcher = Command::new("/bin/sh")
                .args(["-c", WATCH])
                .env_clear()
                .current_dir("/")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn()?;
            let line = watcher.stdin.take().ok_or(io::ErrorKind::BrokenPipe)?;
            Ok(Self { watcher, line })
        }

        /// The start of `cli` through `become_cli`, so the watcher knows its pid before it runs. The caller sets its stdio.
        pub fn command(&self, cli: Command) -> io::Result<Command> {
            fcntl(&self.line, FcntlArg::F_SETFD(FdFlag::empty()))?;
            let line = self.line.as_raw_fd().to_string();
            Ok(through(&std::env::current_exe()?, BECOME, &line, &cli))
        }

        /// Has the watcher let go as soon as `cli` has ended, also while a process it left behind holds its stdout open. Once
        /// this process is gone too, the pid can be another process's.
        pub fn follow(self, cli: &Child) -> Following {
            let pid = cli.id();
            Following(std::thread::spawn(move || {
                // It can fail for want of a descriptor. If it keeps failing, a CLI that may outlive a killed wrapper is better
                // than a signal to another process.
                let mut tries = 0..GRACE.as_millis() / POLL.as_millis();
                while wait_ended(pid).is_err() && tries.next().is_some() {
                    std::thread::sleep(POLL);
                }
                self.let_go();
            }))
        }

        pub(super) fn let_go(mut self) {
            let _ = self.line.write_all(b"ended\n");
            // A CLI that ended before it told its pid leaves the watcher waiting for one more line.
            drop(self.line);
            let _ = self.watcher.wait();
        }
    }

    #[cfg(not(target_os = "linux"))]
    impl Following {
        /// Waits until the watcher has let go. Comes before the CLI is reaped: until this returns, the watcher may still kill
        /// its pid.
        pub fn release(self) {
            let _ = self.0.join();
        }
    }

    pub fn end_as(cli: ExitStatus) -> i32 {
        if let Some(signal) = cli.signal() {
            let _ = signal_hook::low_level::emulate_default_handler(signal);
        }
        exit_code(cli)
    }

    /// Tells the watcher at the other end of the inherited descriptor `line` this process's pid, then becomes the CLI.
    #[cfg(not(target_os = "linux"))]
    pub fn become_cli(line: RawFd, cli: &[OsString]) -> i32 {
        let told = OpenOptions::new()
            .write(true)
            .open(format!("/dev/fd/{line}"))
            .and_then(|mut line| writeln!(line, "{}", std::process::id()))
            .and_then(|()| Ok(close(line)?));
        exec(told, cli)
    }

    #[cfg(target_os = "linux")]
    pub fn ends_with_us(check: &Command) -> Command {
        // The program that runs now, also when an update has replaced its file.
        let exe = Path::new("/proc/self/exe");
        through(exe, BECOME, &std::process::id().to_string(), check)
    }

    /// Has the system kill this process once the wrapper `parent` is gone, then becomes the CLI.
    #[cfg(target_os = "linux")]
    pub fn become_cli(parent: u32, cli: &[OsString]) -> i32 {
        let bound = nix::sys::prctl::set_pdeathsig(Signal::SIGKILL);
        // The signal does not come for a parent that was gone before.
        if std::os::unix::process::parent_id() != parent {
            return 1;
        }
        exec(bound.map_err(io::Error::from), cli)
    }

    /// Becomes the CLI if this process is `ready`. Returns the exit code of a start that failed.
    fn exec(ready: io::Result<()>, cli: &[OsString]) -> i32 {
        let error = match (ready, cli) {
            (Ok(()), [program, args @ ..]) => Command::new(program).args(args).exec(),
            (Ok(()), []) => io::ErrorKind::InvalidInput.into(),
            (Err(error), _) => error,
        };
        let program = cli.first().map(PathBuf::from).unwrap_or_default();
        eprintln!(
            "harness-switch: cannot start {}: {error}",
            program.display()
        );
        127
    }

    pub fn forward_signals(target: Arc<Target>) -> Arc<AtomicBool> {
        let _ = keep_ended_children();
        let came = Arc::new(AtomicBool::new(false));
        for signal in FORWARDED {
            let _ = signal_hook::flag::register(signal as i32, Arc::clone(&came));
        }
        forward(target, &FORWARDED);
        came
    }

    fn forward(target: Arc<Target>, signals: &[Signal]) {
        // Handlers only set flags; this thread does the forwarding. A signal that arrives while
        // no child is running stays pending until the next child exists.
        let pending: Vec<(Signal, Arc<AtomicBool>)> = signals
            .iter()
            .filter_map(|&signal| {
                let flag = Arc::new(AtomicBool::new(false));
                signal_hook::flag::register(signal as i32, Arc::clone(&flag)).ok()?;
                Some((signal, flag))
            })
            .collect();
        std::thread::spawn(move || {
            loop {
                let pid = target.pid();
                if let Some(pid) = *pid {
                    for (signal, flag) in &pending {
                        if flag.swap(false, Ordering::SeqCst) {
                            send(pid, *signal);
                        }
                    }
                }
                drop(pid);
                std::thread::sleep(POLL);
            }
        });
    }
}

#[cfg(not(unix))]
mod imp {
    use std::fs::File;
    use std::io::{self, Write};
    use std::os::windows::io::AsHandle;
    use std::path::PathBuf;
    use std::process::{Child, ChildStdin, Command, ExitStatus};
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
    use std::time::Duration;

    use super::Target;

    const POLL: Duration = Duration::from_millis(20);
    /// What a child's stdin pipe holds.
    const PIPE: usize = 64 * 1024;

    pub fn exit_code(status: ExitStatus) -> i32 {
        status.code().unwrap_or(1)
    }

    pub fn terminate(child: &mut Child) {
        let _ = child.kill();
        let _ = child.wait();
    }

    /// Nothing here signals a pid, and a process keeps its own as long as `Child` has it open.
    pub fn wait_unreaped(child: &mut Child) -> bool {
        child.wait().is_ok()
    }

    /// Windows has no write that gives up when the pipe is full, so each one waits on a thread of its own. When a process
    /// the child left behind holds its stdin, a write under way ends only once that process reads on or exits.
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

        /// Whether the write under way got through, or `None` while nobody can tell. The child can have the bytes long
        /// before their write reports that, so a report that is not there after `wait` proves nothing.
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

    /// The file that holds back the report of this write of a line's last byte while it exists. Only the tests of a debug
    /// build name one: nothing else makes a report late every time.
    fn held_by_a_test(job: &Job) -> Option<PathBuf> {
        if !cfg!(debug_assertions) || !matches!(job, Job::Write(piece) if piece.len() == 1) {
            return None;
        }
        let held = std::env::var_os("HARNESS_SWITCH_TEST_HELD_REPORT")?;
        Some(PathBuf::from(held)).filter(|held| held.exists())
    }

    pub fn forward_signals(_target: Arc<Target>) -> Arc<AtomicBool> {
        Arc::default()
    }

    /// Windows cannot replace a process, so the caller never had the CLI's own, and ending it ends no CLI.
    pub struct StandIn;

    impl StandIn {
        pub fn start() -> io::Result<Self> {
            Ok(Self)
        }

        pub fn command(&self, cli: Command) -> io::Result<Command> {
            Ok(cli)
        }

        pub fn follow(self, _cli: &Child) -> Self {
            self
        }

        pub fn release(self) {}
    }

    pub fn end_as(cli: ExitStatus) -> i32 {
        exit_code(cli)
    }

    /// Ctrl-C and Ctrl-Break reach every process on the console; the handler keeps this one alive for the child.
    pub fn run_in_foreground(command: &mut Command) -> io::Result<i32> {
        let mut child = command.spawn()?;
        let _ = ctrlc::set_handler(|| {});
        Ok(child.wait().map_or(1, exit_code))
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
            stand_in.let_go();
            let _ = done.send(());
        });
        let released = released.recv_timeout(Duration::from_secs(5));
        released.expect("the watcher still waits");
    }
}

#[cfg(all(test, unix))]
mod target_tests {
    use super::*;

    /// A caller reaps the child once this returns, and then the signal under way could reach another process.
    #[test]
    fn a_target_is_not_let_go_while_a_signal_is_under_way() {
        let target = Arc::new(Target::default());
        *target.pid() = Some(1);
        let under_way = target.pid();
        let (done, let_go) = mpsc::channel();
        let reaping = Arc::clone(&target);
        std::thread::spawn(move || {
            reaping.clear();
            let _ = done.send(());
        });
        let early = let_go.recv_timeout(Duration::from_millis(200));
        assert_eq!(early, Err(RecvTimeoutError::Timeout));
        drop(under_way);
        let after = let_go.recv_timeout(Duration::from_secs(5));
        after.expect("let go once the signal is out");
        assert!(!target.is_set());
    }
}
