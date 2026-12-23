//! The parts of child-process handling that differ between Unix and Windows.

use std::io::{Read, Write};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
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

/// Forwards termination signals to the process whose id is in `pid` (0 means none yet). The flag is true once one came.
/// A no-op on Windows, where the child shares our console group.
pub fn forward_signals(pid: Arc<AtomicU32>) -> Arc<AtomicBool> {
    imp::forward_signals(pid)
}

/// Runs a child that has our stdio, as if it had taken our place: it gets the signals that come to us, and we stop when it does
/// and only while it is stopped. Ctrl-C reaches the whole foreground group of a terminal, so there the child has that one
/// already. Calls `started` once the child runs.
pub fn run_in_foreground(
    command: &mut Command,
    started: impl FnOnce(),
) -> std::io::Result<ExitStatus> {
    imp::run_in_foreground(command, started)
}

/// Ends this process by the signal that ended the child. Returns when none did.
pub fn end_like(status: ExitStatus) {
    imp::end_like(status);
}

#[cfg(unix)]
mod imp {
    use std::fs::File;
    use std::io::{self, Write};
    use std::os::fd::AsFd;
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Child, ChildStdin, Command, ExitStatus};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::time::{Duration, Instant};

    use nix::errno::Errno;
    use nix::fcntl::{FcntlArg, OFlag, fcntl};
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    use nix::sys::signal::{SigSet, Signal, kill, raise};
    use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
    use nix::unistd::{Pid, getpgrp, tcgetpgrp};

    const GRACE: Duration = Duration::from_secs(3);
    const POLL: Duration = Duration::from_millis(20);
    const FORWARDED: [Signal; 4] = [
        Signal::SIGINT,
        Signal::SIGTERM,
        Signal::SIGHUP,
        Signal::SIGQUIT,
    ];
    /// What a terminal stops a group with: on Ctrl-Z, and when a background group reads or writes there.
    const STOPS: [Signal; 3] = [Signal::SIGTSTP, Signal::SIGTTIN, Signal::SIGTTOU];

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

    /// Stops us by the signal that stopped the CLI, so the shell says the same as without us.
    fn stop_by(signal: Signal) {
        let _ = raise(signal);
        if STOPS.contains(&signal) {
            let _ = SigSet::from(signal).thread_unblock();
            hold_stops();
        }
    }

    pub fn run_in_foreground(
        command: &mut Command,
        started: impl FnOnce(),
    ) -> io::Result<ExitStatus> {
        let watched = [&FORWARDED[..], &[Signal::SIGUSR1, Signal::SIGUSR2]].concat();
        // A handler ends in the CLI as the default action, which would end what `nohup` keeps alive. So a signal that our
        // caller ignores gets its handler only once the CLI has the same from us.
        let ignored = ignored(&watched);
        let (late, early): (Vec<_>, Vec<_>) = watched
            .into_iter()
            .partition(|signal| ignored.contains(signal));
        // The others get it before the CLI runs, or a Ctrl-C right after its start would end us and leave it at the terminal.
        let mut signals = watch(early);
        let child = command.spawn()?;
        signals.extend(watch(late));
        // After that, because a child starts with the signals held that its parent holds.
        hold_stops();
        started();
        let from_keys = |signal| matches!(signal, Signal::SIGINT | Signal::SIGQUIT);
        forward(
            Arc::new(AtomicU32::new(child.id())),
            signals,
            move |signal| !(from_keys(signal) && in_foreground()),
        );
        Ok(wait(&child))
    }

    /// Which of these signals our caller had ignored when it started us. Linux tells in `/proc`. Elsewhere only a call that is
    /// unsafe does.
    fn ignored(signals: &[Signal]) -> Vec<Signal> {
        let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        let mask = status
            .lines()
            .find_map(|line| line.strip_prefix("SigIgn:"))
            .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok());
        let Some(mask) = mask else {
            return ignored_by_a_shell(signals);
        };
        let is_ignored = |signal: &Signal| mask >> (*signal as i32 - 1) & 1 == 1;
        signals.iter().copied().filter(is_ignored).collect()
    }

    /// A shell starts with the same signals ignored as we did, and cannot trap those.
    fn ignored_by_a_shell(signals: &[Signal]) -> Vec<Signal> {
        let numbers = signals.iter().map(|signal| *signal as i32);
        let script: String = numbers
            .map(|number| format!("trap 'echo {number}' {number}; kill -{number} $$\n"))
            .collect();
        let output = Command::new("/bin/sh").args(["-c", &script]).output();
        let Some(output) = output.ok().filter(|output| output.status.success()) else {
            return Vec::new();
        };
        let trapped = String::from_utf8_lossy(&output.stdout);
        let trapped: Vec<&str> = trapped.lines().collect();
        let is_ignored =
            |signal: &Signal| !trapped.contains(&(*signal as i32).to_string().as_str());
        signals.iter().copied().filter(is_ignored).collect()
    }

    fn wait(child: &Child) -> ExitStatus {
        let pid = i32::try_from(child.id()).map_or(Pid::this(), Pid::from_raw);
        let news = WaitPidFlag::WUNTRACED | WaitPidFlag::WCONTINUED;
        let mut cli = Cli::Runs;
        loop {
            // By the time we act on a stop it can be over: a signal to the group also stops and continues us, between any two
            // steps. To stop for an old one would leave the shell and a running CLI both reading the terminal. So each step
            // first asks for later news.
            let wait = match cli {
                Cli::Runs => news,
                Cli::Stopped(_) | Cli::WeGoOn => news | WaitPidFlag::WNOHANG,
            };
            match (waitpid(pid, Some(wait)), &cli) {
                (Ok(WaitStatus::Exited(_, code)), _) => return ExitStatus::from_raw(code << 8),
                (Ok(WaitStatus::Signaled(_, signal, _)), _) => {
                    return ExitStatus::from_raw(signal as i32);
                }
                (Ok(WaitStatus::Stopped(_, signal)), _) => {
                    cli = Cli::Stopped(signal);
                    // Nobody can hold a SIGSTOP. One for the group is about to stop us too, and if it did so between the next
                    // look and our own stop, we would stop once more after the shell let us go on.
                    if !STOPS.contains(&signal) {
                        std::thread::sleep(POLL);
                    }
                }
                // Our parent sees only us, so a CLI that stopped alone would leave the terminal without a shell.
                (Ok(WaitStatus::StillAlive), Cli::Stopped(signal)) if still_stopped(child) => {
                    stop_by(*signal);
                    cli = Cli::WeGoOn;
                }
                // A shell continues the group. Whoever continued only us means the CLI.
                (Ok(WaitStatus::StillAlive), Cli::WeGoOn) => {
                    send(child.id(), Signal::SIGCONT);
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
    fn still_stopped(child: &Child) -> bool {
        let status = std::fs::read_to_string(format!("/proc/{}/status", child.id()));
        let status = status.unwrap_or_default();
        let state = status.lines().find_map(|line| line.strip_prefix("State:"));
        state.is_none_or(|state| state.trim_start().starts_with(['T', 't']))
    }

    /// Whether what is typed at our terminal goes to our process group.
    fn in_foreground() -> bool {
        File::open("/dev/tty").is_ok_and(|terminal| tcgetpgrp(terminal) == Ok(getpgrp()))
    }

    pub fn end_like(status: ExitStatus) {
        if let Some(signal) = status.signal() {
            let _ = signal_hook::low_level::emulate_default_handler(signal);
        }
    }

    pub fn forward_signals(pid: Arc<AtomicU32>) -> Arc<AtomicBool> {
        let came = Arc::new(AtomicBool::new(false));
        for signal in FORWARDED {
            let _ = signal_hook::flag::register(signal as i32, Arc::clone(&came));
        }
        forward(pid, watch(FORWARDED), |_| true);
        came
    }

    /// From here on these signals only set their flags.
    fn watch(signals: impl IntoIterator<Item = Signal>) -> Vec<(Signal, Arc<AtomicBool>)> {
        signals
            .into_iter()
            .filter_map(|signal| {
                let flag = Arc::new(AtomicBool::new(false));
                signal_hook::flag::register(signal as i32, Arc::clone(&flag)).ok()?;
                Some((signal, flag))
            })
            .collect()
    }

    fn forward(
        pid: Arc<AtomicU32>,
        pending: Vec<(Signal, Arc<AtomicBool>)>,
        passes_on: impl Fn(Signal) -> bool + Send + 'static,
    ) {
        // This thread does the forwarding. A signal that arrives while
        // no child is running stays pending until the next child exists.
        std::thread::spawn(move || {
            loop {
                let target = pid.load(Ordering::SeqCst);
                if target != 0 {
                    for (signal, flag) in &pending {
                        if flag.swap(false, Ordering::SeqCst) && passes_on(*signal) {
                            send(target, *signal);
                        }
                    }
                }
                std::thread::sleep(POLL);
            }
        });
    }
    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_shell_finds_the_signals_that_our_caller_ignores() {
            const IGNORING: &str = "HARNESS_SWITCH_TEST_IGNORING";
            let signals = [&FORWARDED[..], &[Signal::SIGUSR1, Signal::SIGUSR2]].concat();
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
    use std::process::{Child, ChildStdin, Command, ExitStatus};
    use std::sync::atomic::{AtomicBool, AtomicU32};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
    use std::time::Duration;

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

    pub fn forward_signals(_pid: Arc<AtomicU32>) -> Arc<AtomicBool> {
        Arc::default()
    }

    /// Ctrl-C and Ctrl-Break reach every process on the console; the handler keeps this one alive for the child.
    pub fn run_in_foreground(
        command: &mut Command,
        started: impl FnOnce(),
    ) -> io::Result<ExitStatus> {
        let _ = ctrlc::set_handler(|| {});
        let mut child = command.spawn()?;
        started();
        Ok(child.wait().unwrap_or_else(|_| ExitStatus::from_raw(1)))
    }

    pub fn end_like(_status: ExitStatus) {}
}
