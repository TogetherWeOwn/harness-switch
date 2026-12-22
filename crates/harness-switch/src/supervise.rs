use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;

use crate::adapter::{Adapter, Replay, Signal, Switching, model_arg};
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
    answered: bool,
}

#[derive(Default)]
struct ReplayLog {
    entries: Vec<ReplayEntry>,
    pending: Vec<(String, Vec<u8>)>,
}

impl ReplayLog {
    fn record(&mut self, slot: String, request_id: String, line: Vec<u8>) {
        self.entries.push(ReplayEntry {
            slot,
            request_id,
            line,
            answered: false,
        });
    }

    /// Notes that the host got the answer to `id`. An accepted setup request takes the place of the earlier ones in its
    /// slot, and a refused one changed nothing. Returns whether the answer ended a turn.
    fn answer(&mut self, id: &str, refused: bool) -> bool {
        if let Some(at) = self.entries.iter().rposition(|e| e.request_id == id) {
            let mut later = self.entries.split_off(at);
            if refused {
                later.remove(0);
            } else {
                later[0].answered = true;
                self.entries.retain(|earlier| earlier.slot != later[0].slot);
            }
            self.entries.append(&mut later);
        }
        let waiting = self.pending.len();
        self.pending.retain(|(pending, _)| pending != id);
        self.pending.len() < waiting
    }
}

/// What the host-stdin thread and the switch share. One lock covers the queue to the child's stdin and the replay log,
/// so a host line is either recorded and queued for the old child before a switch, or queued for the new child after it.
/// A switch holds the lock from its first step, so a line the host sends meanwhile waits for the new child.
struct Link {
    stdin: Option<Sender<Vec<u8>>>,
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
    stdin: Sender<Vec<u8>>,
    stdout: ChildStdout,
}

fn spawn(mut command: Command) -> io::Result<Spawned> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;
    match (child.stdin.take(), child.stdout.take()) {
        (Some(stdin), Some(stdout)) => Ok(Spawned {
            child,
            stdin: feed(stdin),
            stdout,
        }),
        _ => Err(io::Error::other("child pipes missing")),
    }
}

/// Writes what is queued to the child, in order, on a thread of its own. A child whose output nobody reads stops
/// reading its input, so the thread that reads the output must never wait for a write, nor for a lock held during one.
/// Dropping the sender closes the child's stdin after the last queued line.
fn feed(mut stdin: ChildStdin) -> Sender<Vec<u8>> {
    let (sender, queue) = mpsc::channel::<Vec<u8>>();
    thread::spawn(move || {
        for line in queue {
            // A failed write means the child is gone; a switch replays what matters.
            if stdin.write_all(&line).is_err() {
                break;
            }
        }
    });
    sender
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
    loop {
        let mut line = Vec::new();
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
        if let Some(stdin) = &link.stdin {
            let _ = stdin.send(line);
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
    let command = adapter
        .command(&setup.binary, &first.home, &args)
        .map_err(io::Error::other);
    let spawned = match command.and_then(spawn) {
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
        session: (switching.session_id_arg)(&args).filter(|_| !(switching.forks)(&args)),
        args,
        shared,
        child: spawned.child,
        account: first.id.clone(),
        tried: vec![first.id.clone()],
        machine: Machine::new(),
    };
    supervisor.pump_stdout(BufReader::new(spawned.stdout))
}

impl<'a> Supervisor<'a> {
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
                Signal::Response { id, refused, .. } => Some((id.clone(), *refused)),
                _ => None,
            };
            let delivered = match self.machine.step(signal, std::mem::take(&mut line)) {
                Step::Forward(lines) => {
                    unresumed = None;
                    if answered.is_some_and(|(id, refused)| {
                        lock(&self.shared.link).replay.answer(&id, refused)
                    }) {
                        self.start_over();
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
                        // The limit is the answer to an open turn, so the host's next turn is a new one.
                        let open = std::mem::take(&mut lock(&self.shared.link).replay.pending);
                        if !open.is_empty() {
                            self.start_over();
                        }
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

    /// The model the host last chose, else the one the start asked for.
    fn model(&self, replay: &ReplayLog) -> Option<String> {
        replay
            .entries
            .iter()
            .rev()
            .find_map(|entry| (self.switching.chosen_model)(&entry.line))
            .or_else(|| model_arg(&self.args))
    }

    fn start_over(&mut self) {
        self.tried = vec![self.account.clone()];
    }

    fn emit(&self, out: &mut impl Write, lines: &[Vec<u8>]) -> io::Result<()> {
        let view = || {
            let model = self.model(&lock(&self.shared.link).replay);
            self.store.view(self.setup, &self.account, model.as_deref())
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
            | Signal::ModelLimitReached {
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
                self.start_over();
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
        let shared = Arc::clone(&self.shared);
        let mut link = lock(&shared.link);
        let model = self.model(&link.replay);
        let opened = |answered: bool| {
            let mut entries = link.replay.entries.iter();
            entries.find_map(|entry| {
                (self.switching.opened_session)(&entry.line).filter(|_| entry.answered == answered)
            })
        };
        let session = opened(true)
            .or_else(|| self.session.clone())
            .or_else(|| opened(false));
        let Some(session) = session else {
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
        let resumed = (self.switching.resume_args)(&self.args, &session);
        // The next CLI is ready to start before the old one stops, so an account it cannot start on costs nothing.
        let ready = loop {
            let Some(next) = self.reserve(now, model.as_deref()) else {
                break None;
            };
            self.tried.push(next.id.clone());
            match self
                .adapter
                .command(&self.setup.binary, &next.home, &resumed)
            {
                Ok(command) => break Some((next.id.clone(), command)),
                Err(error) => {
                    self.store.log(
                        now,
                        &format!("switch-skipped account={} reason=cannot-start", next.id),
                    );
                    eprintln!("harness-switch: cannot move to {}: {error}", next.id);
                }
            }
        };
        let Some((next_id, command)) = ready else {
            self.store.log(now, "no-account-left");
            let free_at = self
                .store
                .view(self.setup, &self.account, model.as_deref())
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
        self.store.log(
            now,
            &format!(
                "switch from={} to={next_id} session={session} strategy={}",
                self.account,
                self.setup.rules.strategy.name()
            ),
        );
        // The old CLI stops first: both share the session's files, and it may still be writing them.
        self.shared.pid.store(0, Ordering::SeqCst);
        proc::terminate(&mut self.child);
        let spawned = match spawn(command) {
            Ok(spawned) => spawned,
            Err(error) => {
                eprintln!(
                    "harness-switch: cannot start {}: {error}",
                    self.setup.binary.display()
                );
                return None;
            }
        };

        let mut replayed = Vec::new();
        let stdin = spawned.stdin;
        for entry in &link.replay.entries {
            let _ = stdin.send(if entry.answered {
                replayed.push(entry.request_id.clone());
                (self.switching.reopen)(&entry.line, &session)
            } else {
                entry.line.clone()
            });
        }
        let _ = stdin.send((self.switching.continue_line)(&session));
        for (_, line) in &link.replay.pending {
            let _ = stdin.send(line.clone());
        }
        // Dropping stdin tells the child the host is done, as the host already told the old one.
        link.stdin = (!link.host_closed).then_some(stdin);
        drop(link);

        self.shared.pid.store(spawned.child.id(), Ordering::SeqCst);
        self.child = spawned.child;
        self.account = next_id;
        self.session = Some(session);
        self.bind();
        Some(Switched {
            reader: BufReader::new(spawned.stdout),
            replayed,
        })
    }

    /// The best account this turn has not tried, with its start recorded under the pick lock, so switches and launches
    /// that pick at once see each other.
    fn reserve(&self, now: i64, model: Option<&str>) -> Option<&'a Account> {
        let picking = self.sessions.pick(now, self.setup.sticky_seconds);
        let usages = self.store.load_all(&self.setup.accounts);
        let cands = launch::candidates(self.setup, &usages, &picking.census);
        let next = rank::pick(&cands, &self.setup.rules, model, now, &self.tried)?;
        if let Err(error) = picking.started(next, now) {
            eprintln!("harness-switch: cannot record the session start: {error}");
        }
        self.setup
            .accounts
            .iter()
            .find(|account| &account.id == next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_log_keeps_accepted_and_open_requests_in_the_order_the_host_sent_them() {
        let mut log = ReplayLog::default();
        for (slot, id) in [
            ("initialize", "init"),
            ("model", "replaced"),
            ("settings", "settings"),
            ("model", "accepted"),
            ("model", "refused"),
            ("model", "open"),
        ] {
            log.record(slot.into(), id.into(), Vec::new());
        }
        for id in ["init", "replaced", "settings", "accepted"] {
            log.answer(id, false);
        }
        log.answer("refused", true);
        let kept: Vec<_> = log
            .entries
            .iter()
            .map(|entry| (entry.request_id.as_str(), entry.answered))
            .collect();
        assert_eq!(
            kept,
            [
                ("init", true),
                ("settings", true),
                ("accepted", true),
                ("open", false)
            ]
        );
    }

    #[test]
    fn with_newline_adds_a_missing_terminator_only() {
        assert_eq!(with_newline(b"a"), b"a\n");
        assert_eq!(with_newline(b"a\n"), b"a\n");
    }
}
