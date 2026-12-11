//! The parts of child-process handling that differ between Unix and Windows.

use std::io::Read;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use std::time::{Duration, Instant};

/// Exit code to report for a child that ended: its own code, or 128 plus the signal that killed it.
pub fn exit_code(status: ExitStatus) -> i32 {
    imp::exit_code(status)
}

/// Stops a child and waits for it. Unix asks first with SIGTERM and kills after three seconds; Windows kills at once.
pub fn terminate(child: &mut Child) {
    imp::terminate(child);
}

/// Runs `command` with no stdin and no stderr and returns its stdout, or `None` when it cannot start, fails to
/// finish within `wait` (it is stopped then), or leaves its stdout open after it exits.
pub fn stdout_within(command: &mut Command, wait: Duration) -> Option<Vec<u8>> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.read_to_end(&mut bytes);
        let _ = tx.send(bytes);
    });
    let deadline = Instant::now() + wait;
    while matches!(child.try_wait(), Ok(None)) {
        if Instant::now() >= deadline {
            terminate(&mut child);
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    rx.recv_timeout(Duration::from_secs(2)).ok()
}

/// Forwards termination signals to the process whose id is in `pid` (0 means none yet).
/// A no-op on Windows, where the child shares our console group.
pub fn forward_signals(pid: Arc<AtomicU32>) {
    imp::forward_signals(pid);
}

/// Waits for a child that shares our terminal and returns its exit code. Ctrl-C already reaches the whole
/// foreground group, so it only keeps this process alive; a termination signal is passed on.
pub fn wait_in_foreground(child: &mut Child) -> i32 {
    imp::wait_in_foreground(child)
}

#[cfg(unix)]
mod imp {
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Child, ExitStatus};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::time::{Duration, Instant};

    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;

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

    pub fn wait_in_foreground(child: &mut Child) -> i32 {
        let swallowed = Arc::new(AtomicBool::new(false));
        for signal in [Signal::SIGINT, Signal::SIGQUIT] {
            let _ = signal_hook::flag::register(signal as i32, Arc::clone(&swallowed));
        }
        forward(
            Arc::new(AtomicU32::new(child.id())),
            &[Signal::SIGTERM, Signal::SIGHUP],
        );
        child.wait().map_or(1, exit_code)
    }

    pub fn forward_signals(pid: Arc<AtomicU32>) {
        forward(pid, &FORWARDED);
    }

    fn forward(pid: Arc<AtomicU32>, signals: &[Signal]) {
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
                let target = pid.load(Ordering::SeqCst);
                if target != 0 {
                    for (signal, flag) in &pending {
                        if flag.swap(false, Ordering::SeqCst) {
                            send(target, *signal);
                        }
                    }
                }
                std::thread::sleep(POLL);
            }
        });
    }
}

#[cfg(not(unix))]
mod imp {
    use std::process::{Child, ExitStatus};
    use std::sync::Arc;
    use std::sync::atomic::AtomicU32;

    pub fn exit_code(status: ExitStatus) -> i32 {
        status.code().unwrap_or(1)
    }

    pub fn terminate(child: &mut Child) {
        let _ = child.kill();
        let _ = child.wait();
    }

    pub fn forward_signals(_pid: Arc<AtomicU32>) {}

    /// Ctrl-C and Ctrl-Break reach every process on the console; the handler keeps this one alive for the child.
    pub fn wait_in_foreground(child: &mut Child) -> i32 {
        let _ = ctrlc::set_handler(|| {});
        child.wait().map_or(1, exit_code)
    }
}
