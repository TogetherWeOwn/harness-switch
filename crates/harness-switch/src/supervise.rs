use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::io::ErrorKind::{Interrupted, WouldBlock};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{ChildStdout, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crate::accounts;
use crate::adapter::{
    Adapter, Cancels, IsPrompt, Opens, Replay, Shown, Signal, Switching, UNANSWERED, UNSENT,
};
use crate::clock;
use crate::config::{Account, CliSetup};
use crate::ids::Ids;
use crate::launch::{self, Picked};
use crate::machine::{Before, Machine, Replayed, Step};
use crate::observe;
use crate::private::LaunchFile;
use crate::proc::{self, Input, OwnedChild, SignalForwarder, StdioConfig};
use crate::rank;
use crate::session_models::SessionModels;
use crate::sessions::{self, Home, Sessions, Start};
use crate::setup_log::{SetupLog, SetupRequest};
use crate::store::Store;
use crate::usage::{AccountId, Quota, Usage, UsageUpdate};

/// How long a new CLI may take for its next answer to the replayed setup. The Agent SDK waits as long for each.
const ANSWER_WAIT: Duration = Duration::from_secs(60);

/// How long the wrapper reads on after it stopped a CLI, for an answer that is there already. The output ends with the CLI,
/// unless a process it left behind holds it open.
const LAST_ANSWERS_WAIT: Duration = Duration::from_secs(1);

/// How long the wrapper waits to hear whether a CLI it stopped got the last byte of a line. A busy machine can take longer.
const REPORT_WAIT: Duration = Duration::from_secs(1);

/// What stderr says of the work a limit ended when no other account carries it on.
const UNCERTAIN: &str =
    "Work that was open may have run, so check its outcome before you repeat it.";
const NONE_RAN: &str = "No open request ran.";
const ALL_ANSWERED: &str = "Every request has its answer.";

/// How many bytes the wrapper reads ahead while it waits for replayed setup or for the answers before a bound open.
const READ_AHEAD: usize = 32 << 20;

#[derive(Default)]
struct ReplayLog {
    entries: SetupLog,
    /// The prompts and other requests that the current CLI has yet to answer. No later CLI gets them.
    others: Vec<Replay>,
    /// The ids of all requests that the current CLI has in full and has yet to answer, also of those whose answer the host
    /// has already.
    owed: HashSet<String>,
    /// The models that the current CLI's prompts run on.
    models: SessionModels,
    /// Whether `owed` and `models` have the line on its way to the current CLI.
    has_next: bool,
    /// What the current CLI has shown of the open prompt of a session.
    turns: HashMap<String, Turn>,
}

#[derive(Debug, Clone, Copy, Default)]
struct Turn {
    /// The model has worked on it.
    worked: bool,
    /// What the CLI showed last.
    last: Option<Shown>,
}

impl Turn {
    /// The CLI showed nothing but an error, so the turn is no answer, however it ends.
    fn failed(&self) -> bool {
        !self.worked && self.last.is_some()
    }
}

impl ReplayLog {
    /// Returns whether the log has `line` now.
    fn note(&mut self, line: &HostLine) -> bool {
        match line.replay.clone() {
            Replay::Keep {
                slot,
                merges,
                request_id,
                opens,
            } => self.entries.push(SetupRequest {
                slot,
                merges,
                request_id,
                line: with_newline(&line.bytes),
                opens,
                answered: false,
                left_out: Vec::new(),
            }),
            other @ (Replay::Prompt { .. } | Replay::Once { .. }) => self.others.push(other),
            Replay::Cancel(_) | Replay::Turn | Replay::Answer { .. } | Replay::No => return false,
        }
        true
    }

    /// The current CLI gets `line`, and with a request it owes an answer. A write that is not done yet says so again, and
    /// on Windows the CLI can have answered by then.
    fn owes(&mut self, switching: &Switching, line: &HostLine) {
        if std::mem::replace(&mut self.has_next, true) {
            return;
        }
        let Some(id) = line.replay.request_id() else {
            return;
        };
        self.owed.insert(id.to_owned());
        if let Replay::Prompt { session, .. } = &line.replay {
            if let Some(session) = session {
                self.models.prompt(id, session);
            }
        } else if let Some(choice) = (switching.chosen_model)(&line.bytes) {
            self.models.choose(id, choice);
        }
    }

    /// The current CLI did not get the noted request `id` after all.
    fn withdraw(&mut self, id: &str) {
        self.others.retain(|other| other.request_id() != Some(id));
        self.entries
            .retain(|entry| entry.answered || entry.request_id != id);
    }

    /// Whether the next CLI gets the request `id` again. Setup does, because it changes only the CLI's own process, except for a
    /// new session.
    fn goes_again(&self, id: &str) -> bool {
        let mut entries = self.entries.iter();
        entries.any(|entry| {
            entry.request_id == id && (entry.answered || entry.opens != Opens::Unnamed)
        })
    }

    /// Whether the request `id`, which a limit answers, may have run. A CLI acts long before it answers and need not show it, so
    /// neither its silence nor the limit proves that nothing ran.
    fn may_have_run(&self, id: &str) -> bool {
        let reads = |other: &Replay| matches!(other, Replay::Once { reads: true, .. });
        !self.goes_again(id) && !self.other(id).is_some_and(reads)
    }

    fn other(&self, id: &str) -> Option<&Replay> {
        let mut others = self.others.iter();
        others.find(|other| other.request_id() == Some(id))
    }

    /// The ids of the requests the host still waits on.
    fn unanswered(&self) -> impl Iterator<Item = &str> {
        let setup = self.entries.iter().filter(|entry| !entry.answered);
        setup
            .map(|entry| entry.request_id.as_str())
            .chain(self.others.iter().filter_map(Replay::request_id))
    }

    /// What the open request `id` opens. An answer nobody waits for opens nothing.
    fn opens(&self, id: &str) -> &Opens {
        match (self.entries.open(id), self.other(id)) {
            (Some(entry), _) => &entry.opens,
            (None, Some(Replay::Once { opens, .. })) => opens,
            _ => &Opens::Nothing,
        }
    }

    /// The session of the prompt that `signal` answers. Only that answer proves that the current CLI took the prompt: it
    /// can tell the host anything else about an open session while the prompt still lies unread in its pipe.
    fn answered_prompt(&self, signal: &Signal) -> Option<String> {
        let id = signal.answers().filter(|_| signal.can_answer_prompt())?;
        match self.other(id)? {
            Replay::Prompt { session, .. } => session.clone(),
            _ => None,
        }
    }

    /// Notes what the current CLI shows of a turn. Without an open prompt it is the history of the session, and so it is while
    /// the CLI opens the session.
    fn show(&mut self, session: String, shown: Shown) {
        let prompts = |other: &Replay| matches!(other, Replay::Prompt { session: Some(of), .. } if *of == session);
        let opens =
            |entry: &SetupRequest| matches!(&entry.opens, Opens::Session(of) if *of == session);
        let mut open = self.entries.iter().filter(|entry| !entry.answered);
        if self.others.iter().any(prompts) && !open.any(opens) {
            let turn = self.turns.entry(session).or_default();
            turn.worked |= shown == Shown::Work;
            turn.last = Some(shown);
        }
    }

    /// Notes the answer to `id` that the host gets. Of the accepted setup requests in a slot only the last one sent still
    /// counts, a refused one changed nothing, and an open one stays. Returns whether the answer ended a turn.
    fn answer(
        &mut self,
        id: &str,
        refused: bool,
        session: Option<String>,
        left_out: Vec<String>,
    ) -> bool {
        if let Some(slot) = self.entries.open(id).map(|entry| entry.slot.clone()) {
            if refused {
                self.entries.refuse(id);
                return false;
            }
            self.entries.accept(id, session, left_out);
            let accepted =
                |entry: &SetupRequest| entry.answered && !entry.merges && entry.slot == slot;
            let mut left = self.entries.iter().filter(|entry| accepted(entry)).count();
            self.entries.retain(|entry| {
                left -= usize::from(accepted(entry));
                !accepted(entry) || left == 0
            });
            return false;
        }
        let mut others = self.others.iter();
        let at = others.position(|other| other.request_id() == Some(id));
        at.is_some_and(|at| matches!(self.others.remove(at), Replay::Prompt { .. }))
    }
}

/// A line from the host. It stays here until a CLI has all of it.
struct HostLine {
    bytes: Vec<u8>,
    replay: Replay,
    /// The replay log has it.
    recorded: bool,
}

impl HostLine {
    /// A line that the replay log has and the next CLI gets again.
    fn again(bytes: Vec<u8>, replay: Replay) -> Self {
        Self {
            bytes,
            replay,
            recorded: true,
        }
    }
}

/// What the thread that reads the host, the thread that writes to the CLIs and the switch share. Nobody holds the lock
/// while waiting for a pipe. A switch holds it from its first step until the next CLI runs, so the old CLI gets nothing
/// more from then on: a host line either is the old CLI's, or goes to the new CLI after the replay.
struct Link {
    /// The current CLI's stdin, until that CLI has everything or takes no more.
    input: Option<Arc<Input>>,
    /// The current CLI's start, which its first prompt makes count.
    start: Option<Start>,
    is_prompt: IsPrompt,
    /// The lines the current CLI gets before the host's next one. The replay log has them.
    replaying: VecDeque<HostLine>,
    /// The line that starts its turn, if there is one, until it has answered its setup. Up to then it gets nothing that could
    /// start one.
    after_setup: Option<Vec<u8>>,
    /// The line on its way to the current CLI.
    next: Option<HostLine>,
    /// How much of `next` the current CLI has.
    sent: usize,
    /// The host's further lines, including any buffered by read-ahead.
    waiting: VecDeque<HostLine>,
    /// The host's answers and cancellations that the current CLI may need before it can finish an outstanding request.
    at_once: VecDeque<HostLine>,
    /// How many bytes came from the host during the current read-ahead.
    ahead: usize,
    /// Space for cancellations queued beyond the limit before the first open.
    cancel_room: usize,
    host_closed: bool,
    /// The wrapper stopped a CLI. What that left unanswered is the wrapper's to answer, and what it asked needs none.
    moved: bool,
    /// A CLI went on after a limit that can have ended some work. What it leaves unanswered is the wrapper's to answer too.
    stayed: bool,
    /// The host's requests. The ids in the log and in every line here are the ones the CLIs get.
    requests: Ids,
    /// The current CLI's questions. The host gets an answer to each into this CLI only.
    questions: Ids,
    /// The host's requests that it cancelled. A CLI that has one may still answer it. No other CLI gets it.
    cancelled: HashSet<String>,
    /// The host's messages whose turn has yet to end.
    turns: usize,
    turn_started: Option<i64>,
    interrupts: Vec<Interrupt>,
    replay: ReplayLog,
    /// Only a fresh ACP process can move to the account of the first chat.
    first_open: FirstOpen,
}

enum FirstOpen {
    Off,
    Ready(Sessions),
    Waiting(io::Result<String>),
}

/// A request of the host to stop the turn that runs.
struct Interrupt {
    request_id: String,
    /// Whether a turn has ended since the CLI got it.
    turn_ended: bool,
}

struct Shared {
    link: Mutex<Link>,
    /// Signalled when anything in `link` but `replay` changes.
    changed: Condvar,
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
    child: OwnedChild,
    stdin: Arc<Input>,
    stdout: ChildStdout,
}

fn spawn(command: &Command, forwarder: &SignalForwarder) -> io::Result<Spawned> {
    let mut child = OwnedChild::spawn_forwarded(command, StdioConfig::piped_inout(), forwarder)?;
    match (child.take_stdin(), child.take_stdout()) {
        (Some(stdin), Some(stdout)) => Ok(Spawned {
            child,
            stdin: Arc::new(Input::new(stdin)?),
            stdout,
        }),
        _ => Err(io::Error::other("child pipes missing")),
    }
}

/// Starts a prospective ACP home and checks all answered setup requests before it can receive the host's open request.
fn start_acp_home(
    command: &Command,
    forwarder: &SignalForwarder,
    setup: &[&SetupRequest],
    classify: fn(&[u8]) -> Signal,
) -> io::Result<(OwnedChild, Arc<Input>, BufReader<ChildStdout>)> {
    let mut child = OwnedChild::spawn_forwarded(command, StdioConfig::piped_inout(), forwarder)?;
    let mut stdin = child
        .take_stdin()
        .ok_or_else(|| io::Error::other("child stdin missing"))?;
    let stdout = child
        .take_stdout()
        .ok_or_else(|| io::Error::other("child stdout missing"))?;
    let mut reader = BufReader::new(stdout);
    for entry in setup {
        let line = entry.line.clone();
        let (written, ready) = mpsc::channel();
        // Read while writing, even if the request or the child's output fills a pipe.
        thread::spawn(move || {
            let _ = written.send(stdin.write_all(&line).map(|()| stdin));
        });
        let deadline = Instant::now() + ANSWER_WAIT;
        let remaining = || deadline.saturating_duration_since(Instant::now());
        let timeout = || io::Error::new(io::ErrorKind::TimedOut, "did not finish initialization");
        loop {
            let (back, line) = line_within(reader, remaining()).ok_or_else(timeout)?;
            reader = back;
            match classify(&line) {
                Signal::Response {
                    id, refused: false, ..
                } if id == entry.request_id => break,
                Signal::Pass if !line.is_empty() && !remaining().is_zero() => {}
                _ => return Err(io::Error::other("did not accept replayed setup")),
            }
        }
        stdin = ready.recv_timeout(remaining()).map_err(|_| timeout())??;
    }
    Ok((child, Arc::new(Input::new(stdin)?), reader))
}

/// Gives each CLI its replay and then the host's lines. A CLI whose output nobody reads stops reading its input, so the
/// thread that reads the output must never wait for room in this pipe, nor for a lock held meanwhile.
fn feed(switching: &Switching, shared: &Shared) {
    loop {
        let mut link = shared.wait_while(|link| link.input.is_none() || link.idle());
        let Some(input) = link.input.clone() else {
            continue;
        };
        match link.write(switching, &input) {
            Ok(()) => shared.changed.notify_all(),
            Err(error) if matches!(error.kind(), WouldBlock | Interrupted) => {
                drop(link);
                input.wait_for_room();
            }
            // This CLI takes no more input. What it does not have in full waits for the next one.
            Err(_) => link.input = None,
        }
    }
}

impl Link {
    fn new(input: Option<Arc<Input>>) -> Self {
        Self {
            input,
            start: None,
            is_prompt: |_| false,
            replaying: VecDeque::new(),
            after_setup: None,
            next: None,
            sent: 0,
            waiting: VecDeque::new(),
            at_once: VecDeque::new(),
            ahead: 0,
            cancel_room: READ_AHEAD,
            host_closed: false,
            moved: false,
            stayed: false,
            requests: Ids::default(),
            questions: Ids::default(),
            cancelled: HashSet::new(),
            turns: 0,
            turn_started: None,
            interrupts: Vec::new(),
            replay: ReplayLog::default(),
            first_open: FirstOpen::Off,
        }
    }

    /// Whether the current CLI is still opening the session that it moves. `agy` works on several requests at once, and would
    /// refuse a model for a session it does not have yet.
    fn opening(&self) -> bool {
        self.after_setup.is_some()
            && self.replay.entries.iter().any(|entry| {
                entry.opens != Opens::Nothing && self.replay.owed.contains(&entry.request_id)
            })
    }

    fn waiting_for_first_open(&self) -> bool {
        matches!(self.first_open, FirstOpen::Waiting(_))
    }

    fn finish_first_open(&mut self) {
        self.first_open = FirstOpen::Off;
        if self.after_setup.is_none() {
            self.ahead = 0;
        }
    }

    fn idle(&self) -> bool {
        if self.waiting_for_first_open() {
            return self.next.is_none() && self.at_once.is_empty();
        }
        let setting_up = self.after_setup.is_some();
        (self.replaying.is_empty() || self.opening())
            && self.next.is_none()
            && self.at_once.is_empty()
            && (setting_up || self.waiting.is_empty() && !self.host_closed)
    }

    /// Whether the wrapper reads no further, which makes the host wait as a CLI that does not read would.
    fn full(&self) -> bool {
        if self.after_setup.is_some() || self.waiting_for_first_open() {
            self.ahead >= READ_AHEAD
        } else {
            self.next.is_some() || !self.waiting.is_empty()
        }
    }

    /// A line of the host as the current CLI gets it. `None` for an answer to a question that is over or that a CLI before
    /// it asked, and for the cancellation of a request that only a CLI before it had.
    fn for_cli(&mut self, switching: &Switching, bytes: Vec<u8>) -> Option<HostLine> {
        // The CLIs take a line with a byte that is no UTF-8 and read U+FFFD there.
        let text = String::from_utf8(bytes)
            .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned());
        let mut bytes = text.into_bytes();
        let mut replay = (switching.replay)(&bytes);
        let id = match &replay {
            Replay::Answer { id } => {
                let id = id.as_deref();
                let own = id.and_then(|id| self.questions.close(id));
                let over = id.is_some_and(|id| self.questions.used(id));
                if own.is_none() && (self.moved || over) {
                    return None;
                }
                own
            }
            Replay::Cancel(Cancels::Request(id)) => {
                let open = self.requests.latest(id).map(str::to_owned);
                if open.is_none() && self.moved {
                    return None;
                }
                self.cancelled.extend(open.clone());
                open
            }
            request => request
                .request_id()
                .map(|id| self.requests.open(id, switching.new_id)),
        };
        if let Some(renamed) = id.and_then(|id| (switching.with_id)(&bytes, &id)) {
            replay = (switching.replay)(&renamed);
            bytes = renamed;
        }
        if replay == Replay::Turn {
            self.turn_started.get_or_insert_with(clock::now);
            self.turns += 1;
        }
        match replay.cancels() {
            Some(Cancels::Session(session)) => {
                let prompts = self.prompts().filter(|(_, of)| *of == Some(session));
                let prompts: Vec<_> = prompts.map(|(id, _)| id.to_owned()).collect();
                self.cancelled.extend(prompts);
            }
            Some(Cancels::Turn) if self.turns > 0 => {
                self.interrupts
                    .extend(replay.request_id().map(|id| Interrupt {
                        request_id: id.to_owned(),
                        turn_ended: false,
                    }));
            }
            Some(Cancels::Turn | Cancels::Request(_)) | None => {}
        }
        Some(HostLine {
            bytes,
            replay,
            recorded: false,
        })
    }

    fn take(&mut self, line: HostLine) {
        let first_open = self.waiting_for_first_open();
        if self.after_setup.is_some() || first_open {
            let at_once = match &line.replay {
                Replay::Answer { .. } => self.after_setup.is_some(),
                Replay::Cancel(Cancels::Request(id)) if first_open => self.replay.owed.contains(id),
                Replay::Cancel(Cancels::Request(id)) => self.replay.entries.open(id).is_some(),
                _ => false,
            };
            if first_open && self.full() && !at_once {
                self.cancel_room = self.cancel_room.saturating_sub(line.bytes.len());
            }
            self.ahead += line.bytes.len();
            if at_once {
                self.at_once.push_back(line);
                return;
            }
        }
        self.waiting.push_back(line);
    }

    /// The next line the current CLI may have.
    fn pop(&mut self) -> Option<HostLine> {
        if self.waiting_for_first_open() {
            return self.at_once.pop_front();
        }
        let setup = match self.opening() {
            true => None,
            false => self.replaying.pop_front(),
        };
        setup
            .or_else(|| self.at_once.pop_front())
            .or_else(|| match self.after_setup {
                Some(_) => None,
                None => self.waiting.pop_front(),
            })
    }

    /// Writes as much as the current CLI has room for, or closes its stdin when the host is done.
    fn write(&mut self, switching: &Switching, input: &Input) -> io::Result<()> {
        if self.next.is_none() {
            if self.check_first_open() {
                return Ok(());
            }
            self.next = self.pop();
        }
        let Some(next) = &mut self.next else {
            self.input = None;
            return Ok(());
        };
        let last = next.bytes.len() - 1;
        if self.sent < last {
            self.sent += input.write(&next.bytes[self.sent..last])?;
            return Ok(());
        }
        // A last byte that has to wait could still reach a process the CLI leaves behind, after the next CLI got the line.
        input.room_for_one()?;
        // The CLI can act on the line once it has the last byte, so the replay log has the line before that.
        if !next.recorded {
            next.recorded = self.replay.note(next);
        }
        self.replay.owes(switching, next);
        input.write(&next.bytes[last..])?;
        if let Some(start) = &mut self.start
            && start.pending()
            && (self.is_prompt)(&next.bytes)
        {
            start.prompted(clock::now());
        }
        self.next = None;
        self.sent = 0;
        self.replay.has_next = false;
        Ok(())
    }

    fn check_first_open(&mut self) -> bool {
        let FirstOpen::Ready(sessions) = &self.first_open else {
            return false;
        };
        let Some(line) = self.waiting.front() else {
            return false;
        };
        self.first_open = match &line.replay {
            Replay::Once { reads: true, .. }
            | Replay::Keep {
                opens: Opens::Nothing,
                ..
            } => return false,
            Replay::Keep {
                opens: Opens::Session(session),
                ..
            } => match sessions.try_get(session) {
                Ok(None) => FirstOpen::Off,
                Ok(Some(_)) => FirstOpen::Waiting(Ok(session.clone())),
                Err(error) => FirstOpen::Waiting(Err(error)),
            },
            _ => FirstOpen::Off,
        };
        self.waiting_for_first_open()
    }

    /// The prompts without an answer, each with its session, that came from the host so far.
    fn prompts(&self) -> impl Iterator<Item = (&String, Option<&String>)> {
        let unsent = self.next.iter().chain(&self.waiting);
        let sent = self.replay.others.iter();
        sent.chain(unsent.map(|line| &line.replay))
            .filter_map(|replay| match replay {
                Replay::Prompt {
                    request_id,
                    session,
                } => Some((request_id, session.as_ref())),
                _ => None,
            })
    }

    /// The request `id`, which no CLI will answer.
    fn lose(&self, switching: &Switching, id: &str) -> Lost {
        let error = if self.cancelled.contains(id) {
            None
        } else if self.unsent().any(|unsent| unsent == id) {
            Some(UNSENT)
        } else {
            Some(UNANSWERED)
        };
        let prompt = || self.prompts().any(|(prompt, _)| prompt == id);
        Lost {
            request_id: id.to_owned(),
            error,
            answer: error.map_or_else(
                || (switching.cancelled)(id, prompt()),
                |error| (switching.unanswered)(id, error),
            ),
        }
    }

    /// Whether the current CLI may be at work on a prompt or a new session. A move would stop it, and no other CLI could do it
    /// instead.
    fn at_work(&self) -> bool {
        let opening = self.replay.entries.iter().filter_map(|entry| {
            let new = !entry.answered && entry.opens == Opens::Unnamed;
            new.then_some(entry.request_id.as_str())
        });
        let others = self.replay.others.iter();
        let prompts = others.filter(|other| matches!(other, Replay::Prompt { .. }));
        opening
            .chain(prompts.filter_map(Replay::request_id))
            .any(|id| !self.cancelled.contains(id))
    }

    /// Takes out the open requests that the host cancelled, before a CLI that has none of them gets the rest. Returns
    /// them. Cancellations go too, because there is nothing left for them to cancel.
    fn take_cancelled(&mut self, switching: &Switching) -> Vec<Lost> {
        let mut ids = self.unanswered();
        ids.retain(|id| self.cancelled.contains(id));
        let lost: Vec<_> = ids.iter().map(|id| self.lose(switching, id)).collect();
        for lost in &lost {
            self.replay.answer(&lost.request_id, true, None, Vec::new());
        }
        self.waiting.retain(|line| {
            let id = line.replay.request_id();
            !matches!(line.replay, Replay::Cancel(_))
                && !id.is_some_and(|id| self.cancelled.contains(id))
        });
        lost
    }

    /// The ids of the requests that no CLI has in full.
    fn unsent(&self) -> impl Iterator<Item = &str> {
        let next = self.next.iter().filter(|next| !next.recorded);
        let lines = next.chain(&self.waiting);
        lines.filter_map(|line| line.replay.request_id())
    }

    /// The ids of the requests the host still waits on.
    fn unanswered(&self) -> Vec<String> {
        let ids = self.replay.unanswered().chain(self.unsent());
        ids.map(str::to_owned).collect()
    }

    /// Whether the current CLI has all of this request of the host.
    fn arrived(&self, id: &str) -> bool {
        let mut unsent = self.next.iter().chain(&self.waiting);
        !unsent.any(|line| line.replay.request_id() == Some(id))
    }

    fn end_turn(&mut self) {
        self.turns = self.turns.saturating_sub(1);
        let mut interrupts = std::mem::take(&mut self.interrupts);
        if self.turns == 0 {
            self.turn_started = None;
            return;
        }
        for interrupt in &mut interrupts {
            interrupt.turn_ended |= self.arrived(&interrupt.request_id);
        }
        self.interrupts = interrupts;
    }

    /// Whether the current CLI has all of the line on its way to it, or `None` while nobody can tell.
    fn landed(&self, wait: Duration) -> Option<bool> {
        match (&self.next, &self.input) {
            (Some(next), Some(input)) if self.sent + 1 == next.bytes.len() => input.landed(wait),
            _ => Some(false),
        }
    }

    /// Whether the host stopped the turn that runs, so that the current CLI ends it. The CLI can answer an interrupt before
    /// or after the end of its turn, and only both together free the next turn.
    fn interrupted(&self) -> bool {
        self.interrupts.iter().any(|interrupt| {
            let id = &interrupt.request_id;
            let next = self.next.as_ref();
            let on_its_way = next.is_some_and(|next| next.replay.request_id() == Some(id));
            let may_have = on_its_way && self.landed(Duration::ZERO) != Some(false);
            (may_have || self.arrived(id))
                && (!interrupt.turn_ended || self.replay.other(id).is_some())
        })
    }

    /// Ends the input of a CLI that has stopped, though a process it left behind may still hold the other end. The next
    /// CLI gets the host's line whole, unless the replay has it, the old CLI had all of it, or it answers the old CLI. Nor
    /// does it get a line that the old CLI may have had, because that can have run. Returns that line.
    fn end_input(&mut self) -> Option<HostLine> {
        self.moved = true;
        let goes_on = |next: &HostLine| {
            let id = next.replay.request_id();
            let once = id.is_some_and(|id| !self.replay.goes_again(id));
            let answer = matches!(next.replay, Replay::Answer { .. });
            (once || !next.recorded) && !answer
        };
        let landed = match &self.next {
            Some(next) if goes_on(next) => self.landed(REPORT_WAIT),
            _ => Some(true),
        };
        self.input = None;
        let mut next = self.next.take();
        if landed == Some(false)
            && let Some(mut line) = next.take()
        {
            if std::mem::take(&mut line.recorded)
                && let Some(id) = line.replay.request_id()
            {
                self.replay.withdraw(id);
            }
            self.waiting.push_front(line);
        }
        self.waiting
            .retain(|line| !matches!(line.replay, Replay::Answer { .. }));
        self.at_once.clear();
        self.replaying.clear();
        self.sent = 0;
        self.replay.has_next = false;
        next.filter(|_| landed.is_none())
    }

    fn replay_setup(&mut self, switching: &Switching, session: &str) -> VecDeque<Replayed> {
        let mut replayed = VecDeque::new();
        for entry in self.replay.entries.iter() {
            let (line, before) = if entry.answered {
                let left_out = entry.left_out.clone();
                let line = (switching.reopen)(&entry.line, session);
                (line, Before::Accepted { left_out })
            } else {
                (entry.line.clone(), Before::Open)
            };
            let replay = (switching.replay)(&line);
            self.replaying.push_back(HostLine::again(line, replay));
            replayed.push_back(Replayed {
                slot: entry.slot.clone(),
                request_id: entry.request_id.clone(),
                opens: entry.opens.clone(),
                before,
            });
        }
        replayed
    }
}

fn with_newline(line: &[u8]) -> Vec<u8> {
    let mut owned = line.to_vec();
    if owned.last() != Some(&b'\n') {
        owned.push(b'\n');
    }
    owned
}

fn pump_stdin(switching: &Switching, driven: bool, shared: &Shared) {
    let mut input = io::stdin().lock();
    loop {
        // Inspect at most one more bounded line when the first open stalls a full queue.
        let look_ahead = shared
            .wait_while(|link| link.full() && !link.waiting_for_first_open())
            .full();
        let mut line = Vec::new();
        let read = if look_ahead {
            (&mut input)
                .take(READ_AHEAD as u64)
                .read_until(b'\n', &mut line)
        } else {
            input.read_until(b'\n', &mut line)
        };
        if !matches!(read, Ok(n) if n > 0) {
            break;
        }
        let mut link = if look_ahead {
            let complete = line.len() < READ_AHEAD || line.ends_with(b"\n");
            let replay = complete.then(|| (switching.replay)(&line));
            let link = shared.wait_while(|link| {
                if !link.full() || !link.waiting_for_first_open() {
                    return link.full();
                }
                if let Some(Replay::Cancel(cancel)) = &replay {
                    if let Cancels::Request(id) = cancel
                        && let Some(id) = link.requests.latest(id)
                        && link.replay.owed.contains(id)
                    {
                        // The initialized CLI can drain this cancellation while the open waits.
                        return !link.at_once.is_empty();
                    }
                    if line.len() <= link.cancel_room {
                        return false;
                    }
                }
                if !link.replay.owed.is_empty()
                    && matches!(link.first_open, FirstOpen::Waiting(Ok(_)))
                {
                    // This frame can hide EOF or the cancellation of an outstanding setup request.
                    // Let the initialized CLI drain the queue before waiting for room for it.
                    link.finish_first_open();
                    shared.changed.notify_all();
                }
                link.full()
            });
            if complete {
                link
            } else {
                drop(link);
                if input.read_until(b'\n', &mut line).is_err() {
                    break;
                }
                lock(&shared.link)
            }
        } else {
            lock(&shared.link)
        };
        let line = if driven {
            link.for_cli(switching, line)
        } else {
            Some(HostLine {
                bytes: line,
                replay: Replay::No,
                recorded: false,
            })
        };
        if let Some(line) = line {
            link.take(line);
        }
        drop(link);
        shared.changed.notify_all();
    }
    lock(&shared.link).host_closed = true;
    shared.changed.notify_all();
}

/// The next line, empty at the end of the output, or `None` when it takes longer than `wait`. The thread that then still
/// reads ends with the wrapper.
fn line_within(
    mut reader: BufReader<ChildStdout>,
    wait: Duration,
) -> Option<(BufReader<ChildStdout>, Vec<u8>)> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let line = next_line(&mut reader);
        let _ = tx.send((reader, line));
    });
    rx.recv_timeout(wait).ok()
}

fn next_line(reader: &mut BufReader<ChildStdout>) -> Vec<u8> {
    let mut line = Vec::new();
    match reader.read_until(b'\n', &mut line) {
        Ok(_) => line,
        Err(_) => Vec::new(),
    }
}

struct Switched {
    reader: BufReader<ChildStdout>,
    replayed: VecDeque<Replayed>,
    /// What the host gets about the questions the old CLI left open.
    withdrawn: Vec<Vec<u8>>,
    lost: Vec<Lost>,
    moving: Moving,
}

/// A request that a stopped CLI left open and no later one gets.
struct Lost {
    request_id: String,
    /// What the wrapper's own answer says went wrong. `None` when the host cancelled the request.
    error: Option<&'static str>,
    answer: Vec<u8>,
}

/// The move of a session that has yet to go on on its new account.
struct Moving {
    session: String,
    /// The limit lines of what goes on there, which the host has not seen.
    limits: Vec<Vec<u8>>,
    /// The session of the prompt that the limit ended.
    prompted: Option<String>,
    /// The old CLI may have run work that no other one gets.
    uncertain: bool,
}

/// Why the wrapper stopped a new CLI.
struct GivenUp {
    why: String,
    /// The rest of its output, unless a thread still waits for that.
    rest: Option<BufReader<ChildStdout>>,
}

struct Supervisor<'a> {
    adapter: &'static Adapter,
    switching: &'static Switching,
    setup: &'a CliSetup,
    store: &'a Store,
    sessions: &'a Sessions,
    args: Vec<OsString>,
    /// The files `args` named at the start, until the first move makes `args` name private copies of them.
    launch_files: Vec<LaunchFile>,
    shared: Arc<Shared>,
    forwarder: SignalForwarder,
    child: OwnedChild,
    account: AccountId,
    /// Accounts this turn already ran on. A new turn starts over, so an account whose limit lifted can take it.
    tried: Vec<AccountId>,
    session: Option<String>,
    /// Where the sessions of this run live.
    homes: HashMap<String, Home>,
    /// The sessions the current CLI showed that it has.
    opened: HashSet<String>,
    /// Those the current account has served.
    served: HashSet<String>,
    /// The model the account was picked for, at the start or by the last switch, or that the host chose there since.
    picked_for: Option<String>,
    /// The account refused that model before, and this start has yet to show whether it still does.
    was_refused: bool,
    machine: Machine,
    /// The account is out, but its CLI may be at work. The session moves once that is over.
    leaving: bool,
    /// Something told the wrapper to stop.
    signalled: Arc<AtomicBool>,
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
    first: Picked<'_>,
) -> i32 {
    let Picked {
        account: first,
        start,
        home,
        ..
    } = first;
    let launch_files = (switching.launch_files)(&args);
    let command = adapter
        .command(&setup.binary, first, &args)
        .map_err(io::Error::other);
    let forwarder = SignalForwarder::start();
    let signalled = forwarder.signalled();
    let spawned = match command.and_then(|command| spawn(&command, &forwarder)) {
        Ok(spawned) => spawned,
        Err(error) => {
            eprintln!(
                "harness-switch: cannot start {}: {error}",
                setup.binary.display()
            );
            return proc::NOT_STARTED;
        }
    };
    let mut link = Link::new(Some(spawned.stdin));
    link.start = Some(start);
    link.is_prompt = (adapter.prompts)(&args).unwrap_or(link.is_prompt);
    let driven = (switching.driven)(&args);
    if driven && adapter.name == "antigravity" && setup.accounts.len() > 1 {
        link.first_open = FirstOpen::Ready(sessions.clone());
    }
    let shared = Arc::new(Shared {
        link: Mutex::new(link),
        changed: Condvar::new(),
    });
    let pump_shared = Arc::clone(&shared);
    thread::spawn(move || pump_stdin(switching, driven, &pump_shared));
    let feed_shared = Arc::clone(&shared);
    thread::spawn(move || feed(switching, &feed_shared));

    let mut supervisor = Supervisor {
        adapter,
        switching,
        setup,
        store,
        sessions,
        session: (adapter.session_id_arg)(&args).filter(|_| !(switching.forks)(&args)),
        was_refused: observe::has_refused(store, &first.id, (adapter.model_arg)(&args).as_deref()),
        picked_for: (adapter.model_arg)(&args),
        args,
        launch_files,
        homes: HashMap::new(),
        shared,
        forwarder,
        child: spawned.child,
        account: first.id.clone(),
        tried: vec![first.id.clone()],
        opened: HashSet::new(),
        served: HashSet::new(),
        machine: Machine::new(),
        leaving: false,
        signalled,
    };
    if let Some((session, home)) = supervisor.session.clone().zip(home) {
        supervisor.homes.insert(session, home);
    }
    let code = supervisor.pump_stdout(BufReader::new(spawned.stdout));
    // The threads keep the link, so the start of a CLI that is gone has to end here.
    let start = lock(&supervisor.shared.link).start.take();
    if let Some(account) = start.as_ref().and_then(Start::unused_prime) {
        let entry = format!("prime-released account={account} reason=no-prompt");
        store.log(clock::now(), &entry);
    }
    code
}

impl<'a> Supervisor<'a> {
    /// The first open can arrive while the CLI is silent. Each read has its own receiver, so
    /// replacing the CLI also discards any late output (including EOF) from its predecessor.
    fn read_before_open(
        &mut self,
        mut reader: BufReader<ChildStdout>,
        out: &mut impl Write,
    ) -> Result<(BufReader<ChildStdout>, Option<Vec<u8>>), String> {
        let shared = Arc::clone(&self.shared);
        let output = Arc::clone(&shared);
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let line = next_line(&mut reader);
            let _guard = lock(&output.link);
            let _ = tx.send((reader, line));
            output.changed.notify_all();
        });
        let mut link = lock(&shared.link);
        loop {
            if let FirstOpen::Waiting(Err(error)) = &link.first_open {
                return Err(format!("cannot read session binding: {error}"));
            }
            if let Ok((reader, line)) = rx.try_recv() {
                return Ok((reader, Some(line)));
            }
            if link.replay.owed.is_empty()
                && let FirstOpen::Waiting(Ok(session)) = &link.first_open
            {
                let session = session.clone();
                let mut replies = Vec::new();
                let next = self.go_home(&session, &mut link, &mut replies)?;
                link.finish_first_open();
                shared.changed.notify_all();
                if let Some(reader) = next {
                    drop(link);
                    self.emit(out, &replies)
                        .map_err(|error| error.to_string())?;
                    return Ok((reader, None));
                }
            } else if link.host_closed && link.waiting_for_first_open() {
                // A setup request may need more input. Drain the queue into the initialized child and let it see EOF.
                link.finish_first_open();
                shared.changed.notify_all();
            }
            link = shared
                .changed
                .wait(link)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// The open is still queued and the initial CLI has answered every setup request.
    fn go_home(
        &mut self,
        session: &str,
        link: &mut Link,
        replies: &mut Vec<Vec<u8>>,
    ) -> Result<Option<BufReader<ChildStdout>>, String> {
        if self.signalled.load(Ordering::SeqCst) || self.leaving {
            return Ok(None);
        }
        let old = self.current().ok_or("missing current account")?;
        let model = self.model(&link.replay);
        let start = link.start.as_mut().ok_or("missing current start")?;
        start.withdraw();
        let mut setup = self.setup;
        let mut picked = launch::for_session(
            self.adapter,
            &mut setup,
            self.store,
            self.sessions,
            session,
            model.as_deref(),
        )
        .ok_or("cannot pick an account for the session")?;
        let home = picked
            .home
            .take()
            .filter(|home| home.known.is_some())
            .ok_or("session binding unavailable during account pick")?;
        self.homes.insert(session.to_owned(), home);
        if picked.account.id == self.account {
            *start = picked.start;
            return Ok(None);
        }
        accounts::prepare(self.adapter, picked.account);
        let command = self
            .adapter
            .command(&setup.binary, picked.account, &self.args);
        if self.signalled.load(Ordering::SeqCst) {
            return Err("stopped before opening the session".to_owned());
        }
        let answered_setup: Vec<&SetupRequest> = link
            .replay
            .entries
            .iter()
            .filter(|entry| entry.answered)
            .collect();
        let started = command.map_err(io::Error::other).and_then(|command| {
            // Each live child keeps its own signal target until the prospective home is ready.
            let forwarder = SignalForwarder::start();
            start_acp_home(&command, &forwarder, &answered_setup, self.adapter.classify)
                .map(|child| (forwarder, child))
        });
        let (forwarder, (child, input, reader)) = match started {
            Ok(started) => started,
            Err(error) => {
                eprintln!("harness-switch: cannot return to the agy acp home account: {error}");
                drop(picked);
                let now = clock::now();
                link.start = Some(
                    self.sessions
                        .pick(now)
                        .start(self.store, &old.id, false, now),
                );
                return Ok(None);
            }
        };
        if self.signalled.load(Ordering::SeqCst) || forwarder.signalled().load(Ordering::SeqCst) {
            return Err("stopped before opening the session".to_owned());
        }
        self.child.terminate();
        link.end_input();
        replies.extend(
            link.take_cancelled(self.switching)
                .into_iter()
                .map(|lost| lost.answer),
        );
        self.setup = setup;
        self.account = picked.account.id.clone();
        link.start = Some(picked.start);
        self.start_over();
        self.was_refused = observe::has_refused(self.store, &self.account, model.as_deref());
        self.signalled = forwarder.signalled();
        self.forwarder = forwarder;
        self.child = child;
        link.input = Some(input);
        Ok(Some(reader))
    }

    fn pump_stdout(&mut self, mut reader: BufReader<ChildStdout>) -> i32 {
        let mut out = io::stdout().lock();
        let mut billing_reported = false;
        // The last switch, until the new account has the setup and then shows the host anything.
        let mut moving: Option<Moving> = None;
        let mut deadline = Instant::now();
        let mut before_open = true;
        let given_up: Option<GivenUp> = loop {
            before_open =
                before_open && !matches!(lock(&self.shared.link).first_open, FirstOpen::Off);
            let line = if self.machine.setting_up() && !reader.buffer().contains(&b'\n') {
                let wait = deadline.saturating_duration_since(Instant::now());
                let Some((back, line)) = line_within(reader, wait) else {
                    break Some(GivenUp {
                        why: format!("did not answer in {} seconds", ANSWER_WAIT.as_secs()),
                        rest: None,
                    });
                };
                reader = back;
                line
            } else if before_open {
                let (back, line) = match self.read_before_open(reader, &mut out) {
                    Ok(read) => read,
                    Err(error) => {
                        eprintln!("harness-switch: {error}");
                        let replies: Vec<_> = {
                            let link = lock(&self.shared.link);
                            link.unsent()
                                .map(|id| link.lose(self.switching, id).answer)
                                .collect()
                        };
                        self.child.terminate();
                        let _ = self.emit(&mut out, &replies);
                        return 1;
                    }
                };
                reader = back;
                let Some(line) = line else {
                    deadline = Instant::now() + ANSWER_WAIT;
                    continue;
                };
                line
            } else {
                next_line(&mut reader)
            };
            if line.is_empty() {
                break None;
            }
            // With no replacement, Claude can repeat the assistant error in the final result.
            // Try once per turn, including when only the result carries the error.
            let mut limit_ends_turn = false;
            let shown = (self.switching.shown)(&line);
            let mut signal = match (self.adapter.classify)(&line) {
                Signal::BillingSuspended { turn_end: true, .. } if billing_reported => {
                    Signal::TurnEnd
                }
                signal => signal,
            };
            if let Signal::BillingSuspended { turn_end, .. } = signal {
                billing_reported = !turn_end;
                limit_ends_turn = turn_end;
            }
            if matches!(signal, Signal::TurnEnd | Signal::SessionId(_)) {
                billing_reported = false;
            }
            let setting_up = self.machine.setting_up();
            let mut guard = lock(&self.shared.link);
            let link = &mut *guard;
            if before_open && matches!(signal, Signal::Asks { .. }) {
                // An outstanding question may need the host's next line before it answers its setup.
                link.finish_first_open();
                self.shared.changed.notify_all();
            }
            // The current CLI answered this one before or never got it, so the line is no answer.
            let stray = |id: &str| !link.replay.owed.remove(id) && link.requests.used(id);
            if signal.answers().is_some_and(stray) {
                continue;
            }
            // The host has the answer to what this question is about, and may have used that id again for another request.
            if let Signal::Asks {
                id,
                about: Some(about),
            } = &signal
                && link.requests.closed(about)
            {
                link.at_once.push_back(HostLine {
                    bytes: (self.switching.dismissed)(id),
                    replay: Replay::Answer { id: None },
                    recorded: false,
                });
                drop(guard);
                self.shared.changed.notify_all();
                let entry = format!(
                    "question-dismissed account={} reason=request-answered",
                    self.account
                );
                self.store.log(clock::now(), &entry);
                continue;
            }
            // The question is over already.
            if let Signal::Withdraws { id, .. } = &signal
                && link.questions.latest(id).is_none()
            {
                continue;
            }
            let accepted = matches!(signal, Signal::Response { refused: false, .. });
            let id = signal.answers();
            let ran_on = id.and_then(|id| link.replay.models.answer(id, accepted));
            if let Some((session, shown)) = shown {
                link.replay.show(session, shown);
            }
            let answered = link.replay.answered_prompt(&signal);
            let turn = answered
                .as_ref()
                .and_then(|it| link.replay.turns.remove(it));
            let turn = turn.unwrap_or_default();
            // Also when the quota ended it, after a part of the answer.
            let ended_well = signal.ends_turn_well();
            if let (Signal::Response { id, .. }, Some(Shown::Quota { resets_at })) =
                (&signal, turn.last)
            {
                signal = Signal::LimitReached {
                    resets_at,
                    session: None,
                    request_id: Some(id.clone()),
                };
            }
            if signal == Signal::TurnEnd {
                link.end_turn();
            }
            let started = link.turn_started;
            drop(guard);
            // The setup can wait for this answer.
            self.shared.changed.notify_all();
            let serves = !setting_up
                && (self.was_refused || self.needs_proof())
                && (self.adapter.served)(&line);
            self.record(&signal, started);
            if serves && self.was_refused {
                self.was_refused = false;
                observe::serve_model(self.store, &self.account, self.picked_for.as_deref());
            }
            if let Some(session) = self.session.clone().filter(|_| serves) {
                self.served.insert(session);
                self.bind();
            }
            let answered = answered.filter(|session| !setting_up && self.opened.contains(session));
            if let Some(session) = answered {
                if turn.failed() {
                    self.home(&session).failed();
                } else {
                    if ended_well {
                        self.served.insert(session.clone());
                        observe::serve_model(self.store, &self.account, ran_on.as_deref());
                    }
                    self.bind_to(&session);
                }
            }
            // What the host gets now.
            let mut lines = Vec::new();
            let mut switched = None;
            match self.machine.step(signal.clone(), line) {
                Step::Forward(shown) => {
                    if !setting_up {
                        moving = None;
                    }
                    let answers = signal.answers().is_some();
                    // The next account gets the refused request again, and the host gets the answer from there.
                    if !setting_up && self.refuses_model(&signal) {
                        switched = self.switch(None, &mut lines);
                    }
                    if switched.is_none() {
                        self.note_answer(signal);
                        lines = shown;
                        self.leaving |= answers && !setting_up && self.must_make_way();
                        // The host gets this answer only after the move, so what it sends next goes to the next account.
                        if answers && self.leaving && !lock(&self.shared.link).at_work() {
                            switched = self.switch(None, &mut lines);
                        }
                    }
                }
                Step::Hold => {}
                Step::Accepted => deadline = Instant::now() + ANSWER_WAIT,
                Step::Answered(line) => {
                    deadline = Instant::now() + ANSWER_WAIT;
                    self.note_answer(signal);
                    lines.push(line);
                }
                Step::Refused(slot) => {
                    let why = match &slot {
                        Some(slot) => format!("refused {}", slot.split(':').next().unwrap_or(slot)),
                        None => "ended the turn".to_owned(),
                    };
                    let rest = Some(reader);
                    break Some(GivenUp { why, rest });
                }
                Step::Switch { held, cause } => {
                    lines = held;
                    switched = self.switch(Some(cause), &mut lines);
                    if switched.is_none() && setting_up {
                        let why = "hit its own limit".to_owned();
                        let rest = Some(reader);
                        break Some(GivenUp { why, rest });
                    }
                    if switched.is_none() {
                        moving = None;
                        // The host gets the limit. When that answers an open turn, the host's next turn is a new one.
                        let mut link = lock(&self.shared.link);
                        if limit_ends_turn {
                            link.end_turn();
                        }
                        if let Some(id) = signal.answers() {
                            link.replay.answer(id, true, None, Vec::new());
                        }
                    }
                }
            }
            if let Some(switched) = switched {
                // The host gets an answer now to what no later account answers.
                let mut replies = switched.withdrawn;
                replies.append(&mut lines);
                let mut lost = switched.lost;
                replies.extend(self.last_answers(Some(reader), &mut lost));
                replies.extend(lost.into_iter().map(|lost| lost.answer));
                lines = replies;
                // Nothing ran on an account that was still setting up, so what goes on ended with the limit before this one.
                moving = moving.filter(|_| setting_up).or(Some(switched.moving));
                billing_reported = false;
                self.machine.replayed(switched.replayed);
                deadline = Instant::now() + ANSWER_WAIT;
                reader = switched.reader;
            }
            let delivered = self.emit(&mut out, &lines);
            if delivered.is_err() {
                self.child.terminate();
                return 1;
            }
            let prompted = moving.as_ref().and_then(|moving| moving.prompted.as_ref());
            match self.start_turn(prompted) {
                Err(why) => {
                    let why = why.to_owned();
                    let rest = Some(reader);
                    break Some(GivenUp { why, rest });
                }
                Ok(replies) => {
                    let replies: Vec<_> = replies.into_iter().map(|lost| lost.answer).collect();
                    if self.emit(&mut out, &replies).is_err() {
                        self.child.terminate();
                        return 1;
                    }
                }
            }
        };
        let failed = given_up.is_some() || self.machine.setting_up();
        if failed {
            self.child.terminate();
        }
        let gave_up = given_up.is_some();
        let (why, rest) = given_up.map_or((None, None), |it| (Some(it.why), it.rest));
        let limits = moving
            .as_mut()
            .map(|moving| std::mem::take(&mut moving.limits));
        let mut released = limits.unwrap_or_default();
        // A limit that names no request ended a turn.
        let answers = |line: &Vec<u8>| (self.adapter.classify)(line).answers().is_some();
        let in_turn = !released.is_empty() && !released.iter().any(answers);
        released.append(&mut self.machine.take_held());
        let mut link = lock(&self.shared.link);
        let mut lost = Vec::new();
        if link.moved || link.stayed {
            released.retain(|line| match (self.adapter.classify)(line).answers() {
                // A new account has answered it, or the host cancelled it. The host hears that below.
                Some(id) if link.requests.closed(id) || link.cancelled.contains(id) => false,
                Some(id) => {
                    link.replay.answer(id, true, None, Vec::new());
                    true
                }
                None => true,
            });
            let ids = link.unanswered();
            lost.extend(ids.iter().map(|id| link.lose(self.switching, id)));
        }
        drop(link);
        let mut replies = self.last_answers(rest, &mut lost);
        if let Some(moving) = moving
            && (failed || !lost.is_empty() || !released.is_empty())
        {
            // The new account stopped before it showed anything, as when the CLI finds no saved conversation to resume,
            // or it did not take the setup.
            let session = sessions::shown(&moving.session);
            let why = why.as_deref().unwrap_or("ended");
            self.store.log(
                clock::now(),
                &format!(
                    "resume-failed account={} session={session} reason={}",
                    self.account,
                    why.replace(' ', "-")
                ),
            );
            let unanswered = |lost: &Lost| lost.error == Some(UNANSWERED);
            let outcome = if moving.uncertain || in_turn || lost.iter().any(unanswered) {
                UNCERTAIN
            } else if !released.is_empty() || lost.iter().any(|it| it.error.is_some()) {
                NONE_RAN
            } else {
                ALL_ANSWERED
            };
            // The host can keep this text, and an account's folder can have a person's name. Only the log names it.
            eprintln!(
                "harness-switch: the CLI on the next account {why} before it resumed session {session}, so the session \
                 stops here. {outcome}"
            );
        }
        replies.extend(lost.into_iter().map(|lost| lost.answer));
        released.splice(..0, replies);
        if self.emit(&mut out, &released).is_err() {
            self.child.terminate();
            return 1;
        }
        if gave_up {
            return 1;
        }
        self.child.wait().map_or(1, proc::exit_code)
    }

    /// The answers to `lost` requests in what a stopped CLI had written. Takes those requests out.
    fn last_answers(
        &self,
        mut rest: Option<BufReader<ChildStdout>>,
        lost: &mut Vec<Lost>,
    ) -> Vec<Vec<u8>> {
        let deadline = Instant::now() + LAST_ANSWERS_WAIT;
        let mut answers = Vec::new();
        while !lost.is_empty()
            && let Some(reader) = rest.take()
            && let wait = deadline.saturating_duration_since(Instant::now())
            && let Some((reader, line)) = line_within(reader, wait)
            && !line.is_empty()
        {
            rest = Some(reader);
            let signal = (self.adapter.classify)(&line);
            // The host does not hear of a limit on what it cancelled.
            let answered = lost.iter().position(|lost| {
                let ends_it = lost.error.is_some() || matches!(signal, Signal::Response { .. });
                ends_it && signal.answers() == Some(lost.request_id.as_str())
            });
            if let Some(at) = answered {
                lost.remove(at);
                answers.push(with_newline(&line));
            }
        }
        answers
    }

    fn note_answer(&mut self, signal: Signal) {
        if let Signal::Response {
            id,
            session,
            refused,
            left_out,
            ..
        } = signal
            && lock(&self.shared.link)
                .replay
                .answer(&id, refused, session, left_out)
        {
            self.start_over();
        }
    }

    /// Lets a new CLI run turns once it has answered its whole setup, or says why none may run there. The host has heard of a
    /// refused open request, but it can leave the CLI without the session the host last `prompted`, or on another model than
    /// the one its account was picked for. Returns the answers to what the host cancelled meanwhile.
    fn start_turn(&mut self, prompted: Option<&String>) -> Result<Vec<Lost>, &'static str> {
        let mut guard = lock(&self.shared.link);
        let link = &mut *guard;
        if self.machine.setting_up() || link.after_setup.is_none() {
            return Ok(Vec::new());
        }
        if prompted.is_some_and(|session| !self.opened.contains(session)) {
            return Err("did not open the session of a prompt");
        }
        let model = self.model(&link.replay);
        if model != self.picked_for && !self.has_room(model.as_deref()) {
            return Err("refused the model it was picked for");
        }
        let replies = link.take_cancelled(self.switching);
        let turn = link.after_setup.take().filter(|line| !line.is_empty());
        let turn = turn.map(|line| HostLine::again(line, Replay::No));
        link.replaying.extend(turn);
        link.ahead = 0;
        drop(guard);
        self.shared.changed.notify_all();
        self.bind();
        Ok(replies)
    }

    /// Whether `signal` refuses the model that the host chooses, while an account that has room is more likely to have it.
    fn refuses_model(&self, signal: &Signal) -> bool {
        let Signal::Response {
            id, refused: true, ..
        } = signal
        else {
            return false;
        };
        let link = lock(&self.shared.link);
        let refused = link
            .replay
            .entries
            .open(id)
            .and_then(|request| (self.switching.chosen_model)(&request.line)?.model);
        if refused.is_none() || refused != self.model(&link.replay) || link.at_work() {
            return false;
        }
        let (model, now) = (refused.as_deref(), clock::now());
        let usages = launch::usages(self.setup, self.store, &BTreeMap::new(), model);
        let cands = launch::candidates(self.setup, &usages, &BTreeMap::new());
        let access = rank::access(&cands, model, now);
        let of = |id: &AccountId| {
            let index = cands.iter().position(|cand| cand.id == id)?;
            Some(access[index])
        };
        let next = rank::pick(&cands, &self.setup.rules, model, now, &self.tried);
        next.is_some_and(|next| of(next) < of(&self.account))
    }

    /// Whether the host has just chosen a model that has no room here, while another account has some. It matters only for a CLI
    /// whose prompt is lost once it hits the limit.
    fn must_make_way(&mut self) -> bool {
        let model = self.model(&lock(&self.shared.link).replay);
        if self.switching.continue_line.is_some() || model == self.picked_for {
            return false;
        }
        self.picked_for = model;
        let (model, now) = (self.picked_for.as_deref(), clock::now());
        let usages = launch::usages(self.setup, self.store, &BTreeMap::new(), model);
        let cands = launch::candidates(self.setup, &usages, &BTreeMap::new());
        let stays = |usage: &Usage| rank::can_continue(usage, model, now);
        let mut own = usages.iter().filter(|(id, _)| id == &self.account);
        !own.any(|(_, usage)| stays(usage))
            && rank::pick(&cands, &self.setup.rules, model, now, &self.tried).is_some()
    }

    fn has_room(&self, model: Option<&str>) -> bool {
        let quota = self.store.quota(model);
        let usages = self.store.load_all(&self.setup.accounts, quota);
        let cands = launch::candidates(self.setup, &usages, &BTreeMap::new());
        rank::order(&cands, &self.setup.rules, model, clock::now())
            .into_iter()
            .any(|index| cands[index].id == &self.account)
    }

    /// The model the session runs after the start and everything a later CLI gets again, in that order. A request still
    /// open counts too: a later CLI gets it as well.
    fn model(&self, replay: &ReplayLog) -> Option<String> {
        replay.entries.iter().fold(
            (self.adapter.model_arg)(&self.args),
            |model, entry| match (self.switching.chosen_model)(&entry.line) {
                Some(choice) => choice.model,
                None => model,
            },
        )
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
            let changed = self.for_host(line);
            let line = changed.as_ref().unwrap_or(line);
            let rewritten = (self.adapter.rewrite)(line, &view);
            out.write_all(rewritten.as_deref().unwrap_or(line))?;
            out.flush()?;
        }
        Ok(())
    }

    /// A line of the CLI with the ids the host knows, when it has others.
    fn for_host(&self, line: &[u8]) -> Option<Vec<u8>> {
        let link = &mut *lock(&self.shared.link);
        let with_id = self.switching.with_id;
        match (self.adapter.classify)(line) {
            Signal::Asks { id, about } => {
                // A CLI waits for one answer under an id, so its question before this one is over.
                if let Some(before) = link.questions.latest(&id).map(str::to_owned) {
                    link.questions.close(&before);
                }
                let id = link.questions.open(&id, self.switching.new_id);
                let asked = with_id(line, &id);
                let own = about.and_then(|about| link.requests.own(&about));
                let line = asked.as_deref().unwrap_or(line);
                own.and_then(|own| (self.switching.with_about)(line, own))
                    .or(asked)
            }
            Signal::Withdraws { id, over } => {
                let shown = link.questions.latest(&id)?.to_owned();
                if over {
                    link.questions.close(&shown);
                }
                with_id(line, &shown)
            }
            answer => with_id(line, &link.requests.close(answer.answers()?)?),
        }
    }

    fn record(&mut self, signal: &Signal, started: Option<i64>) {
        let shown = match signal {
            Signal::ClaudeWeek(week, update) => {
                let source = crate::store::WeekSource::Turn(*week, update.clone());
                if let Err(error) =
                    self.store
                        .record_week(&self.account, started.unwrap_or_default(), source)
                {
                    eprintln!("harness-switch: cannot record usage: {error}");
                }
                None
            }
            Signal::Usage(update) => {
                self.update_usage(&self.account, update.clone(), started);
                None
            }
            Signal::Rejected(update) => {
                self.update_usage(&self.account, update.clone(), started);
                return;
            }
            Signal::FullUsage { .. } => {
                if let Some(current) = self.current() {
                    observe::record_since(
                        self.store,
                        current,
                        signal.clone(),
                        Quota::Main,
                        started,
                    );
                }
                return;
            }
            Signal::SessionId(session) => Some(session.clone()),
            Signal::Response {
                id,
                session,
                refused: false,
                ..
            } => {
                let asked = self.machine.asked(id);
                let opens = match asked {
                    Some(replayed) => replayed.opens.session(session.clone()),
                    None => lock(&self.shared.link)
                        .replay
                        .opens(id)
                        .session(session.clone()),
                };
                if asked.is_some_and(|replayed| matches!(replayed.before, Before::Accepted { .. }))
                {
                    // The host opened this one before the move, so it is not the latest.
                    self.opened.extend(opens);
                    None
                } else {
                    opens
                }
            }
            // A limit can come before the line that names the session. Its own session id fills that gap, but never
            // replaces the session the start or the CLI already named.
            Signal::LimitReached {
                session: Some(session),
                ..
            }
            | Signal::BillingSuspended {
                session: Some(session),
                ..
            }
            | Signal::ModelLimitReached {
                session: Some(session),
                ..
            }
            | Signal::SignedOut {
                session: Some(session),
            }
            | Signal::Disabled {
                session: Some(session),
                ..
            } => match &self.session {
                Some(known) if known != session => {
                    self.store.log(
                        clock::now(),
                        &format!(
                            "session-kept account={} session={known} limit-named={session}",
                            self.account
                        ),
                    );
                    None
                }
                _ => Some(session.clone()),
            },
            Signal::TurnEnd => {
                self.start_over();
                None
            }
            Signal::Response {
                unauthenticated: true,
                ..
            }
            | Signal::Unauthenticated => {
                if let Some(current) = self.current() {
                    observe::doubt(self.store, current, clock::now());
                }
                return;
            }
            Signal::ModelRefused { model } => {
                if let Some(current) = self.current() {
                    observe::refuse_model(self.store, current, model, clock::now());
                }
                return;
            }
            Signal::Response { .. } => None,
            _ => return,
        };
        if let Some(session) = shown {
            self.opened.insert(session.clone());
            self.session = Some(session);
        }
        self.bind();
    }

    fn current(&self) -> Option<&'a Account> {
        let mut accounts = self.setup.accounts.iter();
        accounts.find(|account| account.id == self.account)
    }

    /// Records the account as the session's own, once its CLI has the session and the setup.
    fn bind(&mut self) {
        if !self.machine.setting_up()
            && let Some(session) = self.session.clone()
            && self.opened.contains(&session)
        {
            self.bind_to(&session);
        }
    }

    /// A session that lives on another account moves once this one has served it. That its CLI opened it proves nothing yet.
    fn bind_to(&mut self, session: &str) {
        let (account, served) = (self.account.clone(), self.served.contains(session));
        self.home(session).ran_on(&account, served);
    }

    fn home(&mut self, session: &str) -> &mut Home {
        let home = self.homes.entry(session.to_owned());
        home.or_insert_with(|| self.sessions.home(session))
    }

    /// Whether it is still open if the account serves the latest session, and that decides where the session lives.
    fn needs_proof(&self) -> bool {
        let Some(session) = &self.session else {
            return true;
        };
        let home = self.homes.get(session);
        !self.served.contains(session) && home.is_none_or(|home| home.is_not(&self.account))
    }

    fn update_usage(&self, account: &AccountId, update: UsageUpdate, started: Option<i64>) {
        let now = clock::now();
        if let Err(error) = self
            .store
            .update(account, update.observed(started.unwrap_or(now)), now)
        {
            eprintln!("harness-switch: cannot record usage: {error}");
        }
    }

    /// Moves the session to the next account, or says no when the CLI goes on. `cause` is the limit that `lines` tell of. It is
    /// `None` when the session waited to leave, and then `lines` are the answer it waited for. Leaves in `lines` what the host
    /// gets now.
    fn switch(&mut self, cause: Option<Signal>, lines: &mut Vec<Vec<u8>>) -> Option<Switched> {
        let now = clock::now();
        let shared = Arc::clone(&self.shared);
        let mut link = lock(&shared.link);
        let out = cause.is_some();
        let limited = cause.as_ref().and_then(Signal::answers).map(str::to_owned);
        let limited = limited.as_deref();
        let setting_up = self.machine.setting_up();
        let cancelled = limited.is_some_and(|id| link.cancelled.contains(id));
        // Of what the limit ended, the next CLI gets only setup, or carries on a turn from what the old one saved of it.
        let goes_on = match limited {
            Some(id) => setting_up || !cancelled && link.replay.goes_again(id),
            None => out && self.switching.continue_line.is_some(),
        };
        let may_have_run = |id| !cancelled && link.replay.may_have_run(id);
        let uncertain = out && !goes_on && limited.is_none_or(may_have_run);
        let mut prompted = None;
        if let (Some(id), false) = (limited, goes_on) {
            if let Some(Replay::Prompt { session, .. }) = link.replay.other(id) {
                prompted = session.clone();
            }
            if cancelled {
                *lines = vec![link.lose(self.switching, id).answer];
            }
            if link.replay.answer(id, true, None, Vec::new()) {
                self.start_over();
            }
        }
        let model = self.model(&link.replay);
        if let Some(cause) = cause
            && let Some(current) = self.current()
        {
            let quota = self.store.quota(model.as_deref());
            observe::record_since(self.store, current, cause, quota, link.turn_started);
        }
        let at_work = link.at_work();
        self.leaving = at_work;
        link.stayed |= at_work || uncertain;
        let why = if self.signalled.load(Ordering::SeqCst) {
            Some("stopped")
        } else if link.interrupted() && !setting_up {
            Some("cancelled")
        } else {
            (at_work || !(self.switching.driven)(&self.args)).then_some("may-have-run")
        };
        let opened = |answered: bool| {
            let mut entries = link.replay.entries.iter();
            entries.find_map(|entry| {
                entry
                    .opens
                    .session(None)
                    .filter(|_| entry.answered == answered)
            })
        };
        let session = opened(true)
            .or_else(|| self.session.clone())
            .or_else(|| opened(false));
        if uncertain && (why.is_some() || session.is_some()) {
            eprintln!(
                "harness-switch: no other account runs the work that hit the limit again. {UNCERTAIN}"
            );
        }
        if let Some(why) = why {
            let entry = format!("switch-skipped account={} reason={why}", self.account);
            self.store.log(now, &entry);
            return None;
        }
        let Some(session) = session else {
            self.store.log(
                now,
                &format!("switch-skipped account={} reason=no-session", self.account),
            );
            let outcome = if limited.is_none() || cancelled || uncertain {
                UNCERTAIN
            } else {
                NONE_RAN
            };
            if out {
                // The host can keep this text too, so only the log names the account.
                eprintln!(
                    "harness-switch: the account hit its limit before {} named a valid session id, so the session \
                     cannot move to another account. {outcome}",
                    self.adapter.name
                );
            }
            return None;
        };
        // The next CLI is ready to start before the old one stops, so an account it cannot start on costs nothing.
        let ready = loop {
            let Some(next) = self.reserve(now, model.as_deref()) else {
                break None;
            };
            self.tried.push(next.account.id.clone());
            match self.next_command(next.account, &session) {
                Ok(command) => break Some((next, command)),
                Err(error) => {
                    self.store.log(
                        now,
                        &format!(
                            "switch-skipped account={} reason=cannot-start",
                            next.account.id
                        ),
                    );
                    // The host can keep this text too, so only the log names the account.
                    eprintln!("harness-switch: cannot move to another account: {error}");
                }
            }
        };
        let Some((next, command)) = ready else {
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
        let next_id = next.account.id.clone();
        self.store.log(
            now,
            &format!(
                "switch from={} to={next_id} session={} strategy={}",
                self.account,
                sessions::shown(&session),
                self.setup.rules.strategy.name()
            ),
        );
        // The old CLI stops first: both share the session's files, and it may still be writing them.
        self.child.terminate();
        let in_doubt = link.end_input();
        if let Some(line) = &in_doubt {
            let entry = format!("delivery-unknown account={}", self.account);
            self.store.log(clock::now(), &entry);
            // The host gets an answer to a request, which says so.
            if line.replay.request_id().is_none() {
                eprintln!(
                    "harness-switch: the CLI stopped, and it is not known whether it had the last line from the host, so no \
                     other account gets that line. {UNCERTAIN}"
                );
            }
        }
        let withdrawn = link.questions.close_all();
        let withdrawn = withdrawn.iter().map(|id| (self.switching.withdrawn)(id));
        let withdrawn = withdrawn.collect();
        let spawned = match spawn(&command, &self.forwarder) {
            Ok(spawned) => spawned,
            Err(error) => {
                eprintln!(
                    "harness-switch: cannot start {}: {error}",
                    self.setup.binary.display()
                );
                return None;
            }
        };

        let mut lost = link.take_cancelled(self.switching);
        let others = std::mem::take(&mut link.replay.others);
        let others = others.iter().filter_map(Replay::request_id);
        lost.extend(others.map(|id| link.lose(self.switching, id)));
        link.replay.owed.clear();
        link.replay.models = SessionModels::default();
        link.replay.turns.clear();
        let replayed = link.replay_setup(self.switching, &session);
        let continue_line = self.switching.continue_line;
        link.after_setup = Some(continue_line.map_or_else(Vec::new, |line| line(&session)));
        link.input = Some(spawned.stdin);
        link.start = Some(next.start);
        drop(link);
        shared.changed.notify_all();

        self.child = spawned.child;
        self.account = next_id;
        self.session = Some(session.clone());
        self.opened.clear();
        self.served.clear();
        self.picked_for = model;
        Some(Switched {
            reader: BufReader::new(spawned.stdout),
            replayed,
            withdrawn,
            lost,
            moving: Moving {
                session,
                limits: if goes_on {
                    std::mem::take(lines)
                } else {
                    Vec::new()
                },
                prompted,
                uncertain: uncertain || in_doubt.is_some(),
            },
        })
    }

    /// The start that goes on with `session` on `account`.
    fn next_command(&mut self, account: &Account, session: &str) -> Result<Command, String> {
        for file in &self.launch_files {
            file.restore(&mut self.args).map_err(|error| {
                format!("cannot write a private copy of a file the start named: {error}")
            })?;
        }
        self.launch_files.clear();
        let resumed = (self.switching.resume_args)(&self.args, session);
        self.adapter.command(&self.setup.binary, account, &resumed)
    }

    /// The best account this turn has not tried, with its start recorded under the pick lock, so switches and launches
    /// that pick at once see each other.
    fn reserve(&mut self, now: i64, model: Option<&str>) -> Option<Picked<'a>> {
        let picking = self.sessions.pick(now);
        let account = launch::next_account(
            self.adapter,
            &mut self.setup,
            self.store,
            &picking,
            model,
            &self.tried,
            now,
        )?;
        Some(Picked::new(&picking, self.store, account, false, now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_that_waits_when_its_cli_stops_does_not_wait_for_the_next_one() {
        let line = |replay| HostLine {
            bytes: b"\n".to_vec(),
            replay,
            recorded: false,
        };
        let answer = Replay::Answer { id: None };
        let mut link = Link::new(None);
        link.waiting.extend([line(answer), line(Replay::No)]);
        link.end_input();
        let kept: Vec<_> = link.waiting.iter().map(|line| &line.replay).collect();
        assert_eq!(kept, [&Replay::No]);
    }

    #[test]
    fn a_line_whose_write_is_reported_after_its_answer_counts_once() {
        let switching = crate::antigravity::ADAPTER.switching.as_ref();
        let switching = switching.expect("agy acp can switch");
        let mut log = ReplayLog::default();
        for (id, method, rest) in [
            ("1", "session/set_model", r#","modelId":"m""#),
            ("2", "session/prompt", ""),
        ] {
            let line = format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{{"sessionId":"s"{rest}}}}}"#
            );
            let replay = (switching.replay)(line.as_bytes());
            let line = HostLine::again(line.into_bytes(), replay);
            log.owes(switching, &line);
            assert!(log.owed.remove(id));
            let model = log.models.answer(id, true);
            assert_eq!(model.as_deref(), (id == "2").then_some("m"));
            log.owes(switching, &line);
            assert!(log.owed.is_empty(), "{id}");
            log.has_next = false;
        }
    }

    #[test]
    fn a_line_whose_last_byte_could_not_be_written_goes_to_the_next_cli() {
        use std::process::Stdio;

        let (shell, run) = if cfg!(windows) {
            ("cmd", "/c")
        } else {
            ("sh", "-c")
        };
        for gone in [false, true] {
            let mut command = Command::new(shell);
            if gone {
                command.args([run, "exit"]);
            }
            let stdio = StdioConfig {
                stdin: Stdio::piped(),
                stdout: Stdio::null(),
                stderr: Stdio::inherit(),
            };
            let mut cli = OwnedChild::spawn_direct(&command, stdio, None).expect("start a shell");
            let input = cli.take_stdin().expect("its stdin");
            if gone {
                cli.wait().expect("it ends");
            }
            let input = Arc::new(Input::new(input).expect("an input"));
            let mut link = Link::new(Some(Arc::clone(&input)));
            link.waiting.push_back(HostLine {
                bytes: b"\n".to_vec(),
                replay: Replay::Turn,
                recorded: false,
            });
            let switching = crate::claude::ADAPTER.switching.as_ref();
            let _ = link.write(switching.expect("claude can switch"), &input);
            input.landed(Duration::from_secs(60));
            assert!(link.end_input().is_none());
            assert_eq!(link.waiting.len(), usize::from(gone));
            cli.terminate();
        }
    }

    #[cfg(unix)]
    fn shell(script: &str) -> (OwnedChild, Arc<SignalForwarder>) {
        let mut cli = Command::new("sh");
        cli.args(["-c", script]);
        let forwarder = Arc::new(SignalForwarder::start());
        let cli = OwnedChild::spawn_direct(&cli, StdioConfig::piped_inout(), Some(&forwarder))
            .expect("start a shell");
        (cli, forwarder)
    }

    #[cfg(unix)]
    #[test]
    fn signals_reach_a_cli_until_it_ends_and_stop_before_it_is_reaped() {
        let (mut cli, forwarder) = shell("read -r line");
        let input = cli.take_stdin();
        let observed = Arc::clone(&forwarder);
        let host = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            let while_it_runs = observed.has_target();
            drop(input);
            while_it_runs
        });
        cli.wait().expect("it ended");
        assert!(!forwarder.has_target());
        assert!(host.join().expect("host"));
    }

    #[cfg(unix)]
    #[test]
    fn no_signal_goes_to_a_cli_that_the_wrapper_stops() {
        let script = "trap 'echo stopping; read -r line; exit 3' TERM; echo ready; while :; do sleep 0.01; done";
        let (mut cli, forwarder) = shell(script);
        let mut output = BufReader::new(cli.take_stdout().expect("its stdout"));
        let input = cli.take_stdin();
        assert_eq!(next_line(&mut output), b"ready\n");
        let observed = Arc::clone(&forwarder);
        let host = thread::spawn(move || {
            assert_eq!(next_line(&mut output), b"stopping\n");
            let while_it_stops = observed.has_target();
            drop(input);
            while_it_stops
        });
        cli.terminate();
        assert!(!host.join().expect("host"));
        assert_eq!(cli.wait().expect("it ended").code(), Some(3));
    }

    #[test]
    fn after_a_move_only_an_answer_to_an_open_question_goes_on() {
        let switching = crate::claude::ADAPTER.switching.as_ref();
        let switching = switching.expect("claude can switch");
        let answer = |ids: &[u8]| {
            let head = br#"{"type":"control_response","response":{"response":{"behavior":"allow","#;
            [&head[..], ids, b"}}\n"].concat()
        };
        let mut link = Link::new(None);
        link.questions.open("open", switching.new_id);
        for moved in [false, true] {
            link.moved = moved;
            for ids in [
                &br#""x":1},"request_id":"old""#[..],
                br#""x":1}"#,
                br#""x":1},"request_id":7"#,
                br#""x":1},"request_id":"\ud800""#,
                br#""x":"\ud800"},"request_id":"old""#,
                b"\"x\":\"\xff\"},\"request_id\":\"old\"",
                br#""x":1},"request_id":"open","request_id":"old""#,
                br#""x":1,"request_id":"open"}},"request_id":"open","y":{"z":{}"#,
            ] {
                let shown = String::from_utf8_lossy(ids).into_owned();
                let gone = link.for_cli(switching, answer(ids)).is_none();
                assert_eq!(gone, moved, "{shown}");
            }
        }
        let bad_byte = answer(b"\"x\":\"\xff\"},\"request_id\":\"open\"");
        let line = link.for_cli(switching, bad_byte.clone());
        let read = String::from_utf8_lossy(&bad_byte).into_owned();
        assert_eq!(line.map(|line| line.bytes), Some(read.into_bytes()));
        assert!(link.for_cli(switching, bad_byte).is_none());
    }

    #[test]
    fn replay_log_keeps_accepted_and_open_requests_in_the_order_the_host_sent_them() {
        for answers in [
            ["init", "replaced", "settings", "accepted"],
            ["init", "accepted", "settings", "replaced"],
        ] {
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
                log.note(&HostLine {
                    bytes: Vec::new(),
                    replay: Replay::Keep {
                        slot: slot.into(),
                        merges: false,
                        request_id: id.into(),
                        opens: Opens::Nothing,
                    },
                    recorded: false,
                });
            }
            for id in answers {
                log.answer(id, false, None, Vec::new());
            }
            log.answer("refused", true, None, Vec::new());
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
                ],
                "{answers:?}"
            );
        }
    }

    #[test]
    fn with_newline_adds_a_missing_terminator_only() {
        assert_eq!(with_newline(b"a"), b"a\n");
        assert_eq!(with_newline(b"a\n"), b"a\n");
    }
}
