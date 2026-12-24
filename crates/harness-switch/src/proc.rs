//! The parts of child-process handling that differ between Unix and Windows.

use std::io::{Read, Write};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// The exit code for a CLI that cannot be started, as in a shell.
pub const NOT_STARTED: i32 = 127;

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

/// Runs a child that has our stdio, as if it had taken our place: it gets each signal that comes to us once, and we stop when it
/// does and only while it is stopped. What goes to our whole process group, as Ctrl-C does, the child has already. Calls
/// `started` once the child runs. No program can catch a SIGKILL or SIGSTOP, so one for us alone stays with us. On Linux the
/// child stops after such a SIGSTOP too.
pub fn run_in_foreground(
    command: &mut Command,
    started: impl FnOnce(),
) -> std::io::Result<ExitStatus> {
    imp::run_in_foreground(command, started)
}

/// The only argument, name included, of a process that [`run_in_foreground`] starts of this program.
pub const WITNESS: &str = "signal-witness";

/// What this program does as that process.
pub fn witness() -> i32 {
    imp::witness()
}

/// Stands in for a CLI that the caller takes this process for: what ends one of the two ends the other the same way.
/// `start` comes before the CLI, so a failure leaves the choice to run it some other way.
pub use imp::StandIn;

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

/// Ends this process by the signal that ended the CLI, or returns the exit code to use.
pub fn end_as(cli: ExitStatus) -> i32 {
    imp::end_as(cli)
}

#[cfg(unix)]
mod imp {
    use std::ffi::OsString;
    use std::fs::File;
    #[cfg(not(target_os = "linux"))]
    use std::fs::OpenOptions;
    use std::io::{self, PipeReader, Read, Write};
    use std::os::fd::AsFd;
    #[cfg(not(target_os = "linux"))]
    use std::os::fd::{AsRawFd, RawFd};
    use std::os::unix::process::{CommandExt, ExitStatusExt, parent_id};
    use std::path::{Path, PathBuf};
    use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, PoisonError};
    #[cfg(not(target_os = "linux"))]
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use nix::errno::Errno;
    #[cfg(not(target_os = "linux"))]
    use nix::fcntl::FdFlag;
    use nix::fcntl::{FcntlArg, OFlag, fcntl};
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    use nix::sys::pthread::{pthread_kill, pthread_self};
    use nix::sys::signal::{SigSet, SigmaskHow, Signal, kill};
    use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
    use nix::unistd::Pid;
    #[cfg(not(target_os = "linux"))]
    use nix::unistd::close;

    use super::{BECOME, Target};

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
    /// What a terminal stops a group with: on Ctrl-Z, and when a background group reads or writes there.
    const STOPS: [Signal; 3] = [Signal::SIGTSTP, Signal::SIGTTIN, Signal::SIGTTOU];

    pub fn exit_code(status: ExitStatus) -> i32 {
        status
            .code()
            .or_else(|| status.signal().map(|signal| 128 + signal))
            .unwrap_or(1)
    }

    /// Whether each of these signals has come.
    type Came = Vec<(Signal, Arc<AtomicBool>)>;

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

    /// The flag belongs to this end of the pipe only, so the other one still waits as before.
    fn never_waits(pipe: impl AsFd) -> io::Result<()> {
        let flags = OFlag::from_bits_retain(fcntl(&pipe, FcntlArg::F_GETFL)?);
        fcntl(&pipe, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
        Ok(())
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

    pub fn run_in_foreground(
        command: &mut Command,
        started: impl FnOnce(),
    ) -> io::Result<ExitStatus> {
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
        let child = command.spawn()?;
        witness.meet(&child);
        // One that came before that is for the CLI too, whoever got it.
        let missed = missed(&child, &signals);
        for signal in &missed {
            send(child.id(), *signal);
        }
        witness.forget(&missed, &signals);
        signals.extend(watch(late));
        // After that, because a child starts with the signals held that its parent holds.
        hold_stops();
        signals.extend(watch_stops());
        started();
        let signals = Arc::new(signals);
        let target = Arc::new(Target::default());
        target.set(&child);
        pass_on_ours(
            Arc::clone(&target),
            Arc::clone(&signals),
            Arc::clone(&witness.notes),
        );
        Ok(wait(&child, &mut witness, &signals, &target))
    }

    /// A process of this program in our process group that only counts signals. One for the whole group, as a key at the
    /// terminal or `kill 0` sends it, comes to the witness and to the CLI. One for us alone comes to neither, and the system
    /// does not tell us which of the two it was. It also acts while we cannot, see [`Pair`]. It ends with us.
    struct Witness {
        process: Option<Child>,
        notes: Arc<Mutex<Option<Notes>>>,
    }

    impl Witness {
        fn start() -> Self {
            let mut process = Self::spawn().ok();
            let notes = process.as_mut().and_then(|process| {
                Some(Notes {
                    questions: process.stdin.take()?,
                    answers: process.stdout.take()?,
                })
            });
            Self {
                process,
                notes: Arc::new(Mutex::new(notes)),
            }
        }

        fn spawn() -> io::Result<Child> {
            let mut program = PathBuf::from("/proc/self/exe");
            if !program.exists() {
                program = std::env::current_exe()?;
            }
            let mut command = Command::new(program);
            command.arg0(super::WITNESS).stderr(Stdio::null());
            command.stdin(Stdio::piped()).stdout(Stdio::piped());
            // It starts with all signals held, so they wait until it can count them.
            let ours = SigSet::all().thread_swap_mask(SigmaskHow::SIG_SETMASK)?;
            let process = command.spawn();
            ours.thread_set_mask()?;
            process
        }

        /// It answers nothing before it knows the CLI.
        fn meet(&self, cli: &Child) {
            let mut notes = self.notes.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(notes) = notes.as_mut() {
                let _ = notes.questions.write_all(&cli.id().to_ne_bytes());
            }
        }

        /// A SIGSTOP for the group stops the witness too, and somebody can have let only us go on. Returns whether that was so,
        /// where the system tells.
        fn wake(&self) -> bool {
            let Some(process) = &self.process else {
                return false;
            };
            let state = state(process.id());
            if state.is_none_or(|state| state == 'T') {
                send(process.id(), Signal::SIGCONT);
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
                let _ = process.kill();
                let _ = process.wait();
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
        wrapper: u32,
        cli: u32,
        /// The witness's own SIGCONT, which a shell sends to the whole group.
        continued: PipeReader,
        /// Both were stopped, and the group has not gone on since.
        both_stopped: bool,
        /// The witness stopped the CLI. The wrapper has not asked for that since, nor has the group gone on.
        held: bool,
        /// Only the wrapper was stopped at the last look.
        apart: bool,
    }

    impl Pair {
        fn on_stdin(continued: PipeReader) -> io::Result<Self> {
            // Without a buffer, so `poll` knows of everything that is still unread.
            let mut questions = File::from(io::stdin().as_fd().try_clone_to_owned()?);
            let mut cli = [0; 4];
            questions.read_exact(&mut cli)?;
            Ok(Self {
                questions,
                wrapper: parent_id(),
                cli: u32::from_ne_bytes(cli),
                continued,
                both_stopped: false,
                held: false,
                apart: false,
            })
        }

        /// Waits for the wrapper's next question. There is none once it is gone.
        fn question(&mut self) -> Option<u8> {
            let pause = PollTimeout::try_from(POLL).ok();
            let pause = pause.filter(|_| cfg!(target_os = "linux"));
            loop {
                let mut unread = [PollFd::new(self.questions.as_fd(), PollFlags::POLLIN)];
                match poll(&mut unread, pause) {
                    Ok(0) => self.look(),
                    Err(Errno::EINTR) => {}
                    _ => break,
                }
            }
            let mut question = [0];
            if self.questions.read_exact(&mut question).is_err() {
                if self.held {
                    send(self.cli, Signal::SIGCONT);
                }
                return None;
            }
            Some(question[0])
        }

        fn look(&mut self) {
            self.group_went_on();
            let was_apart = std::mem::take(&mut self.apart);
            if state(self.wrapper) != Some('T') {
                self.both_stopped = false;
            } else if state(self.cli).is_none_or(|state| "TtZX".contains(state)) {
                self.both_stopped = true;
            } else if !was_apart {
                // One of the two can be a moment ahead of the other.
                self.apart = true;
            } else if self.both_stopped {
                // Somebody let only the CLI go on.
                send(self.wrapper, Signal::SIGCONT);
            } else {
                send(self.cli, Signal::SIGSTOP);
                self.held = true;
                if self.group_went_on() {
                    // Maybe before that stop.
                    send(self.cli, Signal::SIGCONT);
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
    fn pass_on_ours(cli: Arc<Target>, signals: Arc<Came>, notes: Arc<Mutex<Option<Notes>>>) {
        std::thread::spawn(move || {
            loop {
                for (signal, came) in signals.iter() {
                    if came.load(Ordering::SeqCst)
                        && was_for_us(*signal, came, &notes)
                        && let Some(cli) = *cli.pid()
                    {
                        send(cli, *signal);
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
    fn missed(child: &Child, signals: &Came) -> Vec<Signal> {
        let came = signals
            .iter()
            .filter(|(_, came)| came.load(Ordering::SeqCst));
        let came: Vec<_> = came.map(|(signal, _)| *signal).collect();
        let handled = in_proc(&child.id().to_string(), "SigCgt:", &came);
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

    /// The CLI's next news. Without any this waits, or if it does not `wait`, returns `StillAlive`. To take the news of its end
    /// frees its pid, so nobody may send that a signal from then on: the witness ends first, and `target` is cleared.
    fn news(
        pid: Pid,
        wait: bool,
        witness: &mut Witness,
        target: &Target,
    ) -> nix::Result<WaitStatus> {
        let any = WaitPidFlag::WUNTRACED | WaitPidFlag::WCONTINUED | WaitPidFlag::WNOHANG;
        loop {
            let ahead = look_ahead(pid, wait);
            if let Ok(WaitStatus::Exited(..) | WaitStatus::Signaled(..)) = ahead {
                witness.end();
            }
            let mut cli = target.pid();
            let news = waitpid(pid, Some(any));
            match news {
                Ok(WaitStatus::Exited(..) | WaitStatus::Signaled(..)) => *cli = None,
                Err(error) if error != Errno::EINTR => *cli = None,
                _ => {}
            }
            drop(cli);
            if !wait || news != Ok(WaitStatus::StillAlive) {
                return news;
            }
            // Else the news was over by now, as a stop is once the CLI goes on, or the system cannot tell ahead.
            if ahead.is_err() {
                std::thread::sleep(POLL);
            }
        }
    }

    /// The next news, left for `waitpid` to take.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn look_ahead(pid: Pid, wait: bool) -> nix::Result<WaitStatus> {
        use nix::sys::wait::{Id, waitid};
        let mut flags = WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT;
        flags |= WaitPidFlag::WSTOPPED | WaitPidFlag::WCONTINUED;
        flags.set(WaitPidFlag::WNOHANG, !wait);
        loop {
            match waitid(Id::Pid(pid), flags) {
                Err(Errno::EINTR) => {}
                news => return news,
            }
        }
    }

    /// nix has no `waitid` for macOS.
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn look_ahead(_pid: Pid, _wait: bool) -> nix::Result<WaitStatus> {
        Err(Errno::ENOSYS)
    }

    fn wait(child: &Child, witness: &mut Witness, signals: &Came, target: &Target) -> ExitStatus {
        let pid = i32::try_from(child.id()).map_or(Pid::this(), Pid::from_raw);
        let mut cli = Cli::Runs;
        loop {
            // By the time we act on a stop it can be over: a signal to the group also stops and continues us, between any two
            // steps. To stop for an old one would leave the shell and a running CLI both reading the terminal. So each step
            // first asks for later news.
            let wait = matches!(cli, Cli::Runs);
            match (news(pid, wait, witness, target), &cli) {
                (Ok(WaitStatus::Exited(_, code)), _) => return ExitStatus::from_raw(code << 8),
                (Ok(WaitStatus::Signaled(_, signal, _)), _) => {
                    return ExitStatus::from_raw(signal as i32);
                }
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
        state(child.id()).is_none_or(|state| "Tt".contains(state))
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
        if parent_id() != parent {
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
        super::NOT_STARTED
    }

    pub fn forward_signals(target: Arc<Target>) -> Arc<AtomicBool> {
        let _ = keep_ended_children();
        let came = Arc::new(AtomicBool::new(false));
        for signal in FORWARDED {
            let _ = signal_hook::flag::register(signal as i32, Arc::clone(&came));
        }
        forward(target, watch(FORWARDED));
        came
    }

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

    fn forward(target: Arc<Target>, pending: Came) {
        // This thread does the forwarding. A signal that arrives while
        // no child is running stays pending until the next child exists.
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
    #[cfg(test)]
    mod tests {
        use super::*;

        #[cfg(target_os = "linux")]
        #[test]
        fn nobody_has_the_pid_of_a_cli_whose_end_was_taken() {
            let sleep = || Command::new("/bin/sleep").arg("60").spawn();
            let mut witness = Witness {
                process: sleep().ok(),
                notes: Arc::default(),
            };
            let mut cli = sleep().expect("a CLI");
            let target = Target::default();
            target.set(&cli);
            let pid = Pid::from_raw(i32::try_from(cli.id()).expect("a pid"));
            let mut next = |wait| news(pid, wait, &mut witness, &target);
            assert_eq!(next(false), Ok(WaitStatus::StillAlive));
            send(cli.id(), Signal::SIGSTOP);
            assert_eq!(next(true), Ok(WaitStatus::Stopped(pid, Signal::SIGSTOP)));
            assert!(target.is_set());
            send(cli.id(), Signal::SIGKILL);
            let killed = WaitStatus::Signaled(pid, Signal::SIGKILL, false);
            assert_eq!(next(true), Ok(killed));
            assert!(!target.is_set() && witness.process.is_none());
            assert!(cli.wait().is_err(), "it was reaped");
        }

        #[test]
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
    pub fn run_in_foreground(
        command: &mut Command,
        started: impl FnOnce(),
    ) -> io::Result<ExitStatus> {
        let _ = ctrlc::set_handler(|| {});
        let mut child = command.spawn()?;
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
