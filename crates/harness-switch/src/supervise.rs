use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;

use crate::adapter::{Adapter, Replay, Signal, Switching};
use crate::clock;
use crate::config::{Account, CliSetup};
use crate::launch;
use crate::machine::{Machine, Step};
use crate::observe;
use crate::proc;
use crate::rank;
use crate::sessions::Sessions;
use crate::store::Store;
use crate::usage::{AccountId, UsageUpdate};

// Billing has no quota reset. Retry independently of full model-specific windows.
const BILLING_RETRY_SECONDS: i64 = 3600;

struct ReplayEntry {
    slot: String,
    request_id: String,
    line: Vec<u8>,
}

#[derive(Default)]
struct ReplayLog {
    entries: Vec<ReplayEntry>,
    pending: Vec<(String, Vec<u8>)>,
}

impl ReplayLog {
    fn record(&mut self, slot: String, request_id: String, line: Vec<u8>) {
        match self.entries.iter_mut().find(|entry| entry.slot == slot) {
            Some(entry) => {
                entry.request_id = request_id;
                entry.line = line;
            }
            None => self.entries.push(ReplayEntry {
                slot,
                request_id,
                line,
            }),
        }
    }
}

/// What the host-stdin thread and the switch share. One lock covers the child's stdin and the replay log,
/// so a host line is either recorded and written to the old child before a switch, or written to the new child after it.
struct Link {
    stdin: Option<ChildStdin>,
    replay: ReplayLog,
    host_closed: bool,
}

struct Shared {
    link: Mutex<Link>,
    pid: Arc<AtomicU32>,
}

fn lock(link: &Mutex<Link>) -> MutexGuard<'_, Link> {
    link.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Spawned {
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
}

fn spawn(
    adapter: &Adapter,
    setup: &CliSetup,
    account: &Account,
    args: &[OsString],
) -> io::Result<Spawned> {
    let mut child = adapter
        .command(&setup.binary, &account.home, args)
        .map_err(io::Error::other)?
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;
    match (child.stdin.take(), child.stdout.take()) {
        (Some(stdin), Some(stdout)) => Ok(Spawned {
            child,
            stdin,
            stdout,
        }),
        _ => Err(io::Error::other("child pipes missing")),
    }
}

fn with_newline(line: &[u8]) -> Vec<u8> {
    let mut owned = line.to_vec();
    if owned.last() != Some(&b'\n') {
        owned.push(b'\n');
    }
    owned
}

fn pump_stdin(replay_of: fn(&[u8]) -> Replay, shared: &Shared) {
    let mut input = io::stdin().lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        if !matches!(input.read_until(b'\n', &mut line), Ok(n) if n > 0) {
            break;
        }
        let replay = replay_of(&line);
        let mut link = lock(&shared.link);
        match replay {
            Replay::Keep { slot, request_id } => {
                link.replay.record(slot, request_id, with_newline(&line));
            }
            Replay::Pending { request_id } => {
                link.replay.pending.push((request_id, with_newline(&line)))
            }
            Replay::No => {}
        }
        if let Some(stdin) = link.stdin.as_mut() {
            // A failed write means the child is gone or being replaced; a switch replays what matters.
            let _ = stdin.write_all(&line).and_then(|()| stdin.flush());
        }
    }
    let mut link = lock(&shared.link);
    link.host_closed = true;
    link.stdin = None;
}

struct Switched {
    reader: BufReader<ChildStdout>,
    replayed: Vec<String>,
}

struct Supervisor<'a> {
    adapter: &'static Adapter,
    switching: &'static Switching,
    setup: &'a CliSetup,
    store: &'a Store,
    sessions: &'a Sessions,
    model: Option<String>,
    args: Vec<OsString>,
    shared: Arc<Shared>,
    child: Child,
    account: AccountId,
    /// Accounts this turn already ran on. A new turn starts over, so an account whose limit lifted can take it.
    tried: Vec<AccountId>,
    session: Option<String>,
    machine: Machine,
}

/// Runs the CLI with its stdio piped through us and moves the session to another account when one hits its limit.
/// Returns the exit code to use.
pub fn run(
    adapter: &'static Adapter,
    switching: &'static Switching,
    setup: &CliSetup,
    store: &Store,
    sessions: &Sessions,
    args: Vec<OsString>,
    first: &Account,
) -> i32 {
    let spawned = match spawn(adapter, setup, first, &args) {
        Ok(spawned) => spawned,
        Err(error) => {
            eprintln!(
                "harness-switch: cannot start {}: {error}",
                setup.binary.display()
            );
            return 127;
        }
    };
    let shared = Arc::new(Shared {
        link: Mutex::new(Link {
            stdin: Some(spawned.stdin),
            replay: ReplayLog::default(),
            host_closed: false,
        }),
        pid: Arc::new(AtomicU32::new(spawned.child.id())),
    });
    proc::forward_signals(Arc::clone(&shared.pid));
    let pump_shared = Arc::clone(&shared);
    thread::spawn(move || pump_stdin(switching.replay, &pump_shared));

    let mut supervisor = Supervisor {
        adapter,
        switching,
        setup,
        store,
        sessions,
        model: crate::adapter::model_arg(&args),
        session: (switching.session_id_arg)(&args),
        args,
        shared,
        child: spawned.child,
        account: first.id.clone(),
        tried: vec![first.id.clone()],
        machine: Machine::new(),
    };
    supervisor.pump_stdout(BufReader::new(spawned.stdout))
}

impl Supervisor<'_> {
    fn pump_stdout(&mut self, mut reader: BufReader<ChildStdout>) -> i32 {
        let mut out = io::stdout().lock();
        let mut line = Vec::new();
        let mut billing_reported = false;
        // The limit lines of the last switch, until the new account shows the host anything.
        let mut unresumed: Option<Vec<Vec<u8>>> = None;
        loop {
            line.clear();
            if !matches!(reader.read_until(b'\n', &mut line), Ok(n) if n > 0) {
                break;
            }
            // With no replacement, Claude can repeat the assistant error in the final result.
            // Try once per turn, including when only the result carries the error.
            let signal = match (self.adapter.classify)(&line) {
                Signal::BillingSuspended { turn_end: true, .. } if billing_reported => {
                    Signal::TurnEnd
                }
                Signal::BillingSuspended { session, turn_end } => {
                    billing_reported = !turn_end;
                    Signal::LimitReached {
                        resets_at: Some(clock::now() + BILLING_RETRY_SECONDS),
                        session,
                    }
                }
                signal => signal,
            };
            if matches!(signal, Signal::TurnEnd | Signal::SessionId(_)) {
                billing_reported = false;
            }
            self.record(&signal);
            let answered = match &signal {
                Signal::Response { id, .. } => Some(id.clone()),
                _ => None,
            };
            let delivered = match self.machine.step(signal, std::mem::take(&mut line)) {
                Step::Forward(lines) => {
                    unresumed = None;
                    if let Some(id) = answered {
                        lock(&self.shared.link)
                            .replay
                            .pending
                            .retain(|(pending, _)| *pending != id);
                    }
                    self.emit(&mut out, &lines)
                }
                Step::Hold | Step::Drop => Ok(()),
                Step::Switch { held, cause } => match self.switch(cause) {
                    Some(switched) => {
                        unresumed = Some(held);
                        billing_reported = false;
                        self.machine.swallow(switched.replayed);
                        reader = switched.reader;
                        Ok(())
                    }
                    None => {
                        unresumed = None;
                        lock(&self.shared.link).replay.pending.clear();
                        self.emit(&mut out, &held)
                    }
                },
            };
            if delivered.is_err() {
                proc::terminate(&mut self.child);
                return 1;
            }
        }
        let mut released = self.machine.take_held();
        if let Some(mut held) = unresumed {
            // The new account stopped before it showed anything, as when the CLI finds no saved conversation to resume.
            // The host gets the limit that ended the turn, so it can send the turn again.
            let session = self.session.as_deref().unwrap_or("-");
            self.store.log(
                clock::now(),
                &format!("resume-failed account={} session={session}", self.account),
            );
            eprintln!(
                "harness-switch: {} ended before it resumed session {session}, so this turn ends with the usage limit; \
                 send it again to retry",
                self.account
            );
            held.append(&mut released);
            released = held;
        }
        if self.emit(&mut out, &released).is_err() {
            proc::terminate(&mut self.child);
            return 1;
        }
        self.child.wait().map_or(1, proc::exit_code)
    }

    fn emit(&self, out: &mut impl Write, lines: &[Vec<u8>]) -> io::Result<()> {
        let view = || {
            self.store
                .view(&self.setup.accounts, &self.account, self.model.as_deref())
        };
        for line in lines {
            let rewritten = (self.adapter.rewrite)(line, &view);
            out.write_all(rewritten.as_deref().unwrap_or(line))?;
            out.flush()?;
        }
        Ok(())
    }

    fn record(&mut self, signal: &Signal) {
        match signal {
            Signal::Usage(update) => {
                self.update_usage(update.clone());
                self.bind();
            }
            Signal::Rejected(update) => self.update_usage(update.clone()),
            Signal::SessionId(session)
            | Signal::Response {
                session: Some(session),
                ..
            } => {
                self.session = Some(session.clone());
                self.bind();
            }
            // A limit can come before the line that names the session. Its own session id fills that gap, but never
            // replaces the session the start or the CLI already named.
            Signal::LimitReached {
                session: Some(session),
                ..
            }
            | Signal::Disabled {
                session: Some(session),
            } => {
                match &self.session {
                    None => self.session = Some(session.clone()),
                    Some(known) if known != session => self.store.log(
                        clock::now(),
                        &format!(
                            "session-kept account={} session={known} limit-named={session}",
                            self.account
                        ),
                    ),
                    Some(_) => {}
                }
                self.bind();
            }
            Signal::TurnEnd => {
                self.tried = vec![self.account.clone()];
                self.bind();
            }
            Signal::Response { .. } => self.bind(),
            _ => {}
        }
    }

    fn bind(&self) {
        if let Some(session) = &self.session
            && let Err(error) = self.sessions.bind(session, &self.account, clock::now())
        {
            eprintln!("harness-switch: cannot record the session: {error}");
        }
    }

    fn update_usage(&self, update: UsageUpdate) {
        if let Err(error) = self.store.update(&self.account, update, clock::now()) {
            eprintln!("harness-switch: cannot record usage: {error}");
        }
    }

    fn switch(&mut self, cause: Signal) -> Option<Switched> {
        let now = clock::now();
        if let Some(current) = self.setup.accounts.iter().find(|a| a.id == self.account) {
            observe::record(self.store, current, cause);
        }
        let Some(session) = self.session.clone() else {
            self.store.log(
                now,
                &format!("switch-skipped account={} reason=no-session", self.account),
            );
            eprintln!(
                "harness-switch: {} hit its limit before {} named a valid session id, so the session cannot move to \
                 another account; send the turn again to retry",
                self.account, self.adapter.name
            );
            return None;
        };
        let Some(next_id) = self.reserve(now) else {
            self.store.log(now, "no-account-left");
            let free_at = self
                .store
                .view(&self.setup.accounts, &self.account, self.model.as_deref())
                .pool
                .all_out_until
                .map_or_else(String::new, |at| {
                    format!("; the first account frees up at {}", clock::rfc3339(at))
                });
            eprintln!(
                "harness-switch: no other {} account can take this session, so it stops here{free_at}",
                self.adapter.name
            );
            return None;
        };
        let next = self
            .setup
            .accounts
            .iter()
            .find(|account| account.id == next_id)?;
        self.store.log(
            now,
            &format!(
                "switch from={} to={next_id} session={session} strategy={}",
                self.account,
                self.setup.rules.strategy.name()
            ),
        );
        self.tried.push(next_id.clone());
        let resumed = (self.switching.resume_args)(&self.args, &session);
        // The old CLI stops first: both share the session's files, and it may still be writing them.
        self.shared.pid.store(0, Ordering::SeqCst);
        proc::terminate(&mut self.child);
        let spawned = match spawn(self.adapter, self.setup, next, &resumed) {
            Ok(spawned) => spawned,
            Err(error) => {
                eprintln!(
                    "harness-switch: cannot start {}: {error}",
                    self.setup.binary.display()
                );
                return None;
            }
        };

        let mut link = lock(&self.shared.link);
        let mut replayed = Vec::new();
        let mut stdin = spawned.stdin;
        for entry in &link.replay.entries {
            let _ = stdin.write_all(&(self.switching.reopen)(&entry.line, &session));
            replayed.push(entry.request_id.clone());
        }
        let _ = stdin.write_all(&(self.switching.continue_line)(&session));
        for (_, line) in &link.replay.pending {
            let _ = stdin.write_all(line);
        }
        let _ = stdin.flush();
        // Dropping stdin tells the child the host is done, as the host already told the old one.
        link.stdin = (!link.host_closed).then_some(stdin);
        drop(link);

        self.shared.pid.store(spawned.child.id(), Ordering::SeqCst);
        self.child = spawned.child;
        self.account = next_id;
        self.bind();
        Some(Switched {
            reader: BufReader::new(spawned.stdout),
            replayed,
        })
    }

    /// The best account this turn has not tried, with its start recorded under the pick lock, so switches and launches
    /// that pick at once see each other.
    fn reserve(&self, now: i64) -> Option<AccountId> {
        let _picking = launch::hold_picks(self.sessions);
        let usages = self.store.load_all(&self.setup.accounts);
        let census = self.sessions.census(now, self.setup.sticky_seconds);
        let cands = launch::candidates(self.setup, &usages, &census);
        let next = rank::pick(
            &cands,
            &self.setup.rules,
            self.model.as_deref(),
            now,
            &self.tried,
        )
        .cloned()?;
        if let Err(error) = self.sessions.started(&next, now) {
            eprintln!("harness-switch: cannot record the session start: {error}");
        }
        Some(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_log_keeps_the_latest_line_per_slot_in_first_seen_order() {
        let mut log = ReplayLog::default();
        log.record("initialize".into(), "1".into(), b"init\n".to_vec());
        log.record("set_model".into(), "2".into(), b"model-a\n".to_vec());
        log.record("set_model".into(), "3".into(), b"model-b\n".to_vec());
        let lines: Vec<_> = log
            .entries
            .iter()
            .map(|e| (e.request_id.as_str(), e.line.as_slice()))
            .collect();
        assert_eq!(lines, [("1", &b"init\n"[..]), ("3", &b"model-b\n"[..])]);
    }

    #[test]
    fn with_newline_adds_a_missing_terminator_only() {
        assert_eq!(with_newline(b"a"), b"a\n");
        assert_eq!(with_newline(b"a\n"), b"a\n");
    }
}
