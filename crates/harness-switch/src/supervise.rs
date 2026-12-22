use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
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

    /// Notes that the host got the answer to `id`. Of the accepted setup requests in a slot only the last one sent still
    /// counts, a refused one changed nothing, and an open one stays. Returns whether the answer ended a turn.
    fn answer(&mut self, id: &str, refused: bool) -> bool {
        if let Some(at) = self.entries.iter().rposition(|e| e.request_id == id) {
            let mut later = self.entries.split_off(at);
            let mut entry = later.remove(0);
            entry.answered = true;
            let replaces = |old: &ReplayEntry| old.answered && old.slot == entry.slot;
            if !refused && !later.iter().any(replaces) {
                self.entries.retain(|earlier| !replaces(earlier));
                self.entries.push(entry);
            }
            self.entries.append(&mut later);
        }
        let waiting = self.pending.len();
        self.pending.retain(|(pending, _)| pending != id);
        self.pending.len() < waiting
    }
}

/// The next line from the host. It stays here until a CLI has all of it, so there is never more than one.
struct HostLine {
    bytes: Arc<[u8]>,
    replay: Replay,
    /// Its last byte is on the way to a CLI, which may act on the line from then on.
    handed_over: bool,
}

/// What the thread that reads the host, the threads that write to the CLIs and the switch share. Nobody holds the lock
/// while reading or writing a pipe. A switch holds it from its first step until the next CLI runs, so a host line either
/// counts for the old CLI, and is in the replay log if it belongs there, or goes to the new CLI after the replay.
struct Link {
    next: Option<HostLine>,
    host_closed: bool,
    replay: ReplayLog,
    /// How many CLIs came before the current one. A writer stops once its own CLI is not the current one.
    switches: usize,
}

struct Shared {
    link: Mutex<Link>,
    /// Signalled when `next`, `host_closed` or `switches` changes.
    changed: Condvar,
    pid: Arc<AtomicU32>,
}

fn lock(link: &Mutex<Link>) -> MutexGuard<'_, Link> {
    link.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    fn wait_while(&self, condition: impl FnMut(&mut Link) -> bool) -> MutexGuard<'_, Link> {
        self.changed
            .wait_while(lock(&self.link), condition)
            .unwrap_or_else(PoisonError::into_inner)
    }
}

struct Spawned {
    child: Child,
    stdin: ChildStdin,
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
            stdin,
            stdout,
        }),
        _ => Err(io::Error::other("child pipes missing")),
    }
}

/// Gives one CLI the `replay` and then the host's lines, on a thread of its own. A CLI whose output nobody reads stops
/// reading its input, so the thread that reads the output must never wait for a write. Returning closes the CLI's stdin.
fn feed(mut stdin: ChildStdin, replay: Vec<u8>, switches: usize, shared: &Shared) {
    if stdin.write_all(&replay).is_err() {
        return;
    }
    drop(replay);
    loop {
        let link = shared.wait_while(|link| {
            let idle = match &link.next {
                Some(next) => next.handed_over,
                None => !link.host_closed,
            };
            idle && link.switches == switches
        });
        let line = match &link.next {
            Some(next) if link.switches == switches => Arc::clone(&next.bytes),
            _ => return,
        };
        drop(link);
        // A CLI acts on a line once it has the end of it. A switch before then leaves the line for the next CLI, and
        // what the old one got of it means nothing.
        let Some((last, start)) = line.split_last() else {
            return;
        };
        if stdin.write_all(start).is_err() {
            return;
        }
        let mut link = lock(&shared.link);
        if link.switches != switches {
            return;
        }
        let replayed = link.hand_over();
        drop(link);
        let written = stdin.write_all(&[*last]).is_ok();
        let mut link = lock(&shared.link);
        if written || replayed {
            link.next = None;
        } else if let Some(next) = &mut link.next {
            next.handed_over = false;
        }
        drop(link);
        shared.changed.notify_all();
        if !written {
            return;
        }
    }
}

impl Link {
    /// Marks the next line as the current CLI's. Returns whether the replay log now has it for a later CLI.
    fn hand_over(&mut self) -> bool {
        let Some(next) = &mut self.next else {
            return false;
        };
        next.handed_over = true;
        let line = &next.bytes;
        match next.replay.clone() {
            Replay::Keep { slot, request_id } => {
                self.replay.record(slot, request_id, with_newline(line));
            }
            Replay::Pending { request_id } => {
                self.replay.pending.push((request_id, with_newline(line)));
            }
            Replay::No => return false,
        }
        true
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
    loop {
        // Reading no further makes the host wait, as a CLI that does not read would.
        drop(shared.wait_while(|link| link.next.is_some()));
        let mut line = Vec::new();
        if !matches!(input.read_until(b'\n', &mut line), Ok(n) if n > 0) {
            break;
        }
        let next = HostLine {
            replay: replay_of(&line),
            bytes: line.into(),
            handed_over: false,
        };
        lock(&shared.link).next = Some(next);
        shared.changed.notify_all();
    }
    lock(&shared.link).host_closed = true;
    shared.changed.notify_all();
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
            next: None,
            host_closed: false,
            replay: ReplayLog::default(),
            switches: 0,
        }),
        changed: Condvar::new(),
        pid: Arc::new(AtomicU32::new(spawned.child.id())),
    });
    proc::forward_signals(Arc::clone(&shared.pid));
    let pump_shared = Arc::clone(&shared);
    thread::spawn(move || pump_stdin(switching.replay, &pump_shared));
    let feed_shared = Arc::clone(&shared);
    thread::spawn(move || feed(spawned.stdin, Vec::new(), 0, &feed_shared));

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
        let mut replay = Vec::new();
        for entry in &link.replay.entries {
            if entry.answered {
                replayed.push(entry.request_id.clone());
                replay.extend((self.switching.reopen)(&entry.line, &session));
            } else {
                replay.extend(&entry.line);
            }
        }
        replay.extend((self.switching.continue_line)(&session));
        for (_, line) in &link.replay.pending {
            replay.extend(line);
        }
        link.switches += 1;
        let switches = link.switches;
        drop(link);
        shared.changed.notify_all();
        thread::spawn(move || feed(spawned.stdin, replay, switches, &shared));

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
            ("model", "open first"),
            ("initialize", "init"),
            ("model", "replaced"),
            ("settings", "settings"),
            ("model", "accepted"),
            ("model", "refused"),
            ("model", "open last"),
        ] {
            log.record(slot.into(), id.into(), Vec::new());
        }
        for id in ["init", "accepted", "settings", "replaced"] {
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
                ("open first", false),
                ("init", true),
                ("settings", true),
                ("accepted", true),
                ("open last", false)
            ]
        );
    }

    #[test]
    fn with_newline_adds_a_missing_terminator_only() {
        assert_eq!(with_newline(b"a"), b"a\n");
        assert_eq!(with_newline(b"a\n"), b"a\n");
    }
}
