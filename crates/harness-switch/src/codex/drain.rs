//! Runs a plain `codex app-server` when another account can take over its chats.
//!
//! Codex signs in once, when it starts, and only one process may write a chat's file. So a chat at its limit goes on on another
//! account only with every other chat of its process. Once a chat hits the limit, the host's lines pass as before until nothing runs
//! in the old process: no turn, no question, no background command. Then the wrapper stops it, waits for its end, starts one on
//! the other account and opens the same chats there. The host gets the limit only after that, with a reset that is now, so it goes on
//! by itself. A chat that cannot move in time gets the limit as Codex wrote it.
//!
//! A chat's home is the account that last served it, as for a session of its own process ([`Home`]). Only the request that opens
//! the first chat says whose it is, and by then a process runs. So one on the chat's home takes its place before Codex sees that
//! request. Chats of other homes that come later open there too, because no open chat is moved for them.
//!
//! Only one process lives at a time, and the host's lines go to the one that is there. While Codex says what it still does and while
//! the processes change, they wait here, in order.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, StdoutLock, Write};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::chats::{Chat, Chats, Head, OWN_ID, Selection, Stay, in_order};
use crate::adapter::{Adapter, Signal};
use crate::clock;
use crate::config::{Account, CliSetup};
use crate::launch::{self, Picked};
use crate::proc::{self, OwnedChild, SignalForwarder, StandIn, StdioConfig};
use crate::rewrite::View;
use crate::sessions::{Home, LastRun, Picking, Sessions, Start};
use crate::store::Store;
use crate::usage::{AccountId, Quota, Usage, Window};
use crate::{accounts, observe, rank, refresh};

/// How long the host may see nothing of a limit. The other turns on that account end at their next model request, so most
/// moves need less.
const HOLD: Duration = Duration::from_secs(600);
/// How long after Codex said that something still runs it is asked again.
const CHECK_EVERY: Duration = Duration::from_secs(2);
/// How long after a turn began or ended Codex is first asked. A subagent's first turn shows a moment after the turn that
/// started it.
const SETTLE: Duration = Duration::from_millis(250);
/// How long Codex has to say what it does.
const CHECK_WAIT: Duration = Duration::from_secs(10);
/// How long Codex has to end once its input has.
const STOP_WAIT: Duration = Duration::from_secs(5);
/// How long a new process has to open every chat. A host such as T3 Code gives up on a request after two minutes, and a failed move
/// takes two of these and two stops.
const OPEN_WAIT: Duration = Duration::from_secs(45);
/// How far ahead the reset of a chat that moved lies, so that it is not over before the host reads it.
const SOON: i64 = 5;
/// How many of Codex's lines may wait for the host.
const LINES_AHEAD: usize = 256;

enum Event {
    /// A line from the host, `None` at the end of them.
    Host(Option<Vec<u8>>),
    /// A line from the app server of this number, `None` at the end of them.
    Codex(u32, Option<Vec<u8>>),
}

/// A running app server.
struct Codex {
    child: OwnedChild,
    /// To the thread that writes them, so that a full pipe never keeps this process from reading. Without it, the input ends.
    lines: Option<Sender<Vec<u8>>>,
    /// One for each line that the reader is ahead.
    ahead: Receiver<()>,
}

impl Codex {
    fn start(
        command: &Command,
        stand_in: StandIn,
        forwarder: &SignalForwarder,
        number: u32,
        events: Sender<Event>,
    ) -> io::Result<Self> {
        let mut child = stand_in.spawn(command, StdioConfig::piped_inout(), forwarder)?;
        let pipes = child.take_stdin().zip(child.take_stdout());
        let (mut stdin, stdout) = pipes.ok_or(io::ErrorKind::BrokenPipe)?;
        let (lines, waiting) = mpsc::channel::<Vec<u8>>();
        thread::spawn(move || {
            for line in waiting {
                if stdin.write_all(&line).is_err() {
                    return;
                }
            }
        });
        let (counted, ahead) = mpsc::sync_channel(LINES_AHEAD);
        thread::spawn(move || {
            let mut stdout = BufReader::new(stdout);
            while let Some(line) = next_line(&mut stdout) {
                let line = Event::Codex(number, Some(line));
                if counted.send(()).is_err() || events.send(line).is_err() {
                    return;
                }
            }
            let _ = events.send(Event::Codex(number, None));
        });
        Ok(Self {
            child,
            lines: Some(lines),
            ahead,
        })
    }

    fn send(&self, line: Vec<u8>) {
        if let Some(lines) = &self.lines {
            // A process that is gone reads nothing. Its end comes as an event.
            let _ = lines.send(line);
        }
    }
}

fn next_line(input: &mut impl BufRead) -> Option<Vec<u8>> {
    let mut line = Vec::new();
    let read = input.read_until(b'\n', &mut line);
    matches!(read, Ok(count) if count > 0).then_some(line)
}

/// A chat at its limit whose last lines the host has yet to get.
struct Held {
    chat: String,
    since: Instant,
    /// The same moment, for the times in the lines.
    written: i64,
    lines: Vec<Vec<u8>>,
    /// The account of the limit and its usage then. A turn that began earlier can still report less than a full window.
    account: AccountId,
    usage: Usage,
}

impl Held {
    /// What its lines show, by the `view` of now. Codex names no date for a time on the day it writes, and T3 Code takes that
    /// day from the end of the turn. So a line that waited past midnight still counts from the day Codex wrote it.
    fn view(&self, mut view: View, can_go_on: bool) -> View {
        let full = |window: &Window| window.used >= 1.0;
        if self.usage.windows.values().any(full) {
            view.own = self.usage.clone();
        }
        if can_go_on {
            view.pool.all_out_until = Some(view.now + SOON);
        }
        view.now = self.written;
        view
    }
}

/// Takes the chats out of `held` that the host has waited for long enough at `now`.
fn overdue(held: &mut Vec<Held>, now: Instant) -> Vec<Held> {
    let late = |held: &Held| now.saturating_duration_since(held.since) >= HOLD;
    let (late, rest) = std::mem::take(held).into_iter().partition(late);
    *held = rest;
    late
}

#[derive(Clone, Copy)]
struct Request<'a> {
    changing: Option<&'a str>,
    wanted: &'a Selection,
}

struct Drain<'a> {
    adapter: &'static Adapter,
    setup: &'a CliSetup,
    store: &'a Store,
    sessions: &'a Sessions,
    args: &'a [OsString],
    model: Option<String>,
    quota: Quota,
    forwarder: SignalForwarder,
    signalled: Arc<AtomicBool>,
    out: StdoutLock<'static>,
    events: Receiver<Event>,
    /// For the reader of the next process.
    to_events: Sender<Event>,

    account: &'a Account,
    start: Start,
    codex: Codex,
    number: u32,
    chats: Chats,
    held: Vec<Held>,
    /// The host's lines that wait for the answers to the wrapper's own questions or for the next process.
    waiting: VecDeque<Option<Vec<u8>>>,
    /// The account is out, another one has room, and the chats go there once they can.
    leaving: bool,
    next_check: Instant,
    /// What has kept the chats here since the limit, so that the log has each reason once.
    waited_for: Vec<&'static str>,
    /// The accounts that did not take the chats.
    tried: Vec<AccountId>,
    /// The processes change. The host gets nothing of that, except the questions of the new one, once it has the chats.
    changing: bool,
    questions: Vec<Vec<u8>>,
    last_id: u64,
    /// For each chat that the host has open.
    homes: HashMap<String, Home>,
    /// The chats whose running turn this account has served.
    served: HashSet<String>,
    /// A chat's home could not start, so all chats that come open on the account that is there.
    homes_fail: bool,

    host_ended: bool,
    host_gone: bool,
    codex_ended: bool,
    silent: bool,
    /// No process has the chats any more.
    lost: bool,
}

/// Whether [`run`] is for this start: there is another account to go to, and the host's lines come on stdin.
pub fn serves(adapter: &Adapter, setup: &CliSetup, args: &[OsString]) -> bool {
    adapter.name == super::ADAPTER.name
        && setup.accounts.len() > 1
        && (adapter.prompts)(args).is_some()
}

/// Starts the app server on the picked account and returns the exit code to use. The caller can take this process for Codex
/// itself, as with [`observe::run`].
pub fn run(
    adapter: &'static Adapter,
    setup: &CliSetup,
    store: &Store,
    sessions: &Sessions,
    args: &[OsString],
    picked: Picked<'_>,
    stand_in: StandIn,
) -> i32 {
    let Picked { account, start, .. } = picked;
    let command = match adapter.command(&setup.binary, account, args) {
        Ok(command) => command,
        Err(error) => {
            eprintln!("harness-switch: {error}");
            return 1;
        }
    };
    let forwarder = SignalForwarder::start();
    let (to_events, events) = mpsc::channel();
    let codex = match Codex::start(&command, stand_in, &forwarder, 0, to_events.clone()) {
        Ok(codex) => codex,
        Err(error) => {
            eprintln!(
                "harness-switch: cannot start {}: {error}",
                setup.binary.display()
            );
            return proc::NOT_STARTED;
        }
    };
    let from_host = to_events.clone();
    thread::spawn(move || {
        let mut host = io::stdin().lock();
        loop {
            let line = next_line(&mut host);
            let ended = line.is_none();
            if from_host.send(Event::Host(line)).is_err() || ended {
                return;
            }
        }
    });
    let model = (adapter.model_arg)(args);
    let mut drain = Drain {
        adapter,
        setup,
        store,
        sessions,
        args,
        quota: store.quota(model.as_deref()),
        model,
        signalled: forwarder.signalled(),
        forwarder,
        out: io::stdout().lock(),
        events,
        to_events,
        account,
        start,
        codex,
        number: 0,
        chats: Chats::default(),
        held: Vec::new(),
        waiting: VecDeque::new(),
        leaving: false,
        next_check: Instant::now(),
        waited_for: Vec::new(),
        tried: Vec::new(),
        changing: false,
        questions: Vec::new(),
        last_id: 0,
        homes: HashMap::new(),
        served: HashSet::new(),
        homes_fail: false,
        host_ended: false,
        host_gone: false,
        codex_ended: false,
        silent: true,
        lost: false,
    };
    drain.pump();
    drain.end()
}

impl<'a> Drain<'a> {
    fn pump(&mut self) {
        while !self.codex_ended && !self.host_gone {
            match self.next(self.due()) {
                Some(Event::Host(line)) => {
                    self.waiting.push_back(line);
                    self.pass_on();
                }
                Some(Event::Codex(_, Some(line))) => self.codex_said(line),
                Some(Event::Codex(_, None)) => self.codex_ended = true,
                None => {}
            }
            let late = overdue(&mut self.held, Instant::now());
            self.show_limit(late, false);
            if self.leaving && !self.host_ended && !self.codex_ended {
                match self.chats.at_work() {
                    Some(why) => self.waits(why),
                    None if Instant::now() >= self.next_check => self.try_to_leave(),
                    None => {}
                }
            }
        }
        self.show_held(None);
    }

    /// The next event of the host or of the process that is there now, or `None` at `until`.
    fn next(&mut self, until: Option<Instant>) -> Option<Event> {
        loop {
            let event = match until {
                None => self.events.recv().ok()?,
                Some(until) => {
                    let wait = until.saturating_duration_since(Instant::now());
                    self.events.recv_timeout(wait).ok()?
                }
            };
            if let Event::Codex(number, line) = &event {
                if *number != self.number {
                    continue;
                }
                if line.is_some() {
                    let _ = self.codex.ahead.try_recv();
                }
            }
            return Some(event);
        }
    }

    /// When something has to be done without an event.
    fn due(&self) -> Option<Instant> {
        let checks = self.leaving && !self.host_ended && self.chats.at_work().is_none();
        let held = self.held.iter().map(|held| held.since + HOLD);
        held.chain(checks.then_some(self.next_check)).min()
    }

    /// Notes what keeps the chats here for now.
    fn waits(&mut self, why: &'static str) {
        if !self.waited_for.contains(&why) {
            self.waited_for.push(why);
            let entry = format!("switch-waits account={} reason={why}", self.account.id);
            self.store.log(clock::now(), &entry);
        }
    }

    /// Gives Codex the host's lines in order. One of them can make others wait again.
    fn pass_on(&mut self) {
        while let Some(line) = self.waiting.pop_front() {
            self.host_said(line);
        }
    }

    fn host_said(&mut self, line: Option<Vec<u8>>) {
        let Some(line) = line else {
            self.host_ended = true;
            self.show_held(None);
            self.codex.lines = None;
            return;
        };
        let head = Head::of(&line);
        if self.chats.is_empty()
            && let Some((chat, model)) = head.as_ref().and_then(Head::goes_on_with)
        {
            self.go_home(&chat, model);
        }
        let selection = head.as_ref().and_then(|head| self.chats.selection(head));
        if let (Some(head), Some(wanted)) = (&head, &selection)
            && let Some(id) = head.id()
            && let Err(message) = self.route(head, wanted)
        {
            let error = json!({"code": -32000, "message": message});
            self.write(format!("{{\"id\":{id},\"error\":{error}}}\n").as_bytes());
            return;
        }
        self.chats.host_said(&line, selection);
        if let Some(why) = self.chats.kept_by().map(str::to_owned) {
            self.stay(&why);
        }
        // Whatever the host wants of a chat, it wants to know first that its turn is over.
        if !self.held.is_empty()
            && let Some(chat) = head.as_ref().and_then(Head::chat)
        {
            self.show_held(Some(&chat));
        }
        if super::starts_turn(&line) {
            // It counts before Codex has it, because Codex can answer and end at once.
            self.start.prompted(clock::now());
        }
        self.codex.send(line);
    }

    fn codex_said(&mut self, line: Vec<u8>) {
        self.silent = false;
        let head = Head::of(&line);
        if head.as_ref().and_then(Head::own_answer).is_some() {
            // It came too late for `ask`.
            return;
        }
        let signal = (self.adapter.classify)(&line);
        if signal == Signal::TurnStart {
            self.start.prompted(clock::now());
        }
        let limited = matches!(signal, Signal::LimitReached { .. });
        let refused = match &signal {
            Signal::ModelRefused { model } => Some(model.clone()),
            _ => None,
        };
        observe::record(self.store, self.account, signal, self.quota);
        let Some(head) = head else {
            self.show(&line);
            return;
        };
        if self.changing {
            if head.asks() {
                self.questions.push(line);
            }
            return;
        }
        if let Some(query) = self.chats.catalog_query(&head) {
            let pooled = query.merge(&line, self.setup, self.store, self.account);
            self.chats.codex_said(&head);
            self.write(pooled.as_deref().unwrap_or(&line));
            return;
        }
        if let Some(chat) = self.chats.codex_said(&head) {
            let home = |chat: &String| self.sessions.home(chat);
            self.homes.entry(chat).or_insert_with_key(home);
        }
        self.note_home(&head, refused);
        if matches!(
            head.method.as_deref(),
            Some("turn/started" | "turn/completed")
        ) {
            self.next_check = self.next_check.max(Instant::now() + SETTLE);
        }
        let goes_on = head.asks() || head.method.as_deref() == Some("turn/started");
        if (limited || !self.held.is_empty())
            && let Some(chat) = head.chat()
        {
            if goes_on {
                self.show_held(Some(&chat));
            } else if let Some(held) = self.held.iter_mut().find(|held| held.chat == chat) {
                held.lines.push(line);
                return;
            } else if limited && self.can_leave(&chat) {
                self.leaving = true;
                self.held.push(Held {
                    chat,
                    since: Instant::now(),
                    written: clock::now(),
                    lines: vec![line],
                    account: self.account.id.clone(),
                    usage: self.store.load(&self.account.id),
                });
                return;
            }
        }
        self.show(&line);
    }

    /// Records where a chat lives once this account has served a turn of it, again as that turn ends, and the model that was
    /// `refused`, which the chat's next start goes by.
    fn note_home(&mut self, head: &Head, refused: Option<String>) {
        let ended = match head.method.as_deref() {
            Some("item/completed" | "error") => false,
            Some("turn/completed" | "thread/closed") => true,
            _ => return,
        };
        let Some(chat) = head.chat() else {
            return;
        };
        let Some(home) = self.homes.get_mut(&chat) else {
            return;
        };
        if refused.is_some() {
            self.served.remove(&chat);
            home.last_run.model = refused;
            home.leave_word();
        } else if ended && self.served.remove(&chat)
            || head.is_work() && self.served.insert(chat.clone())
        {
            home.last_run = LastRun::default();
            home.ran_on(&self.account.id, true);
        }
        if !self.chats.opened(&chat) {
            self.homes.remove(&chat);
        }
    }

    /// Puts a process on the account of `chat` in place of this one, which has no chat yet. As with a start that names the
    /// chat, that is its home, or the next account when its home cannot serve it.
    fn go_home(&mut self, chat: &str, model: Option<String>) {
        let home = self.sessions.get(chat);
        let Some(home) =
            home.filter(|home| home.account != self.account.id || home.last_run.model.is_some())
        else {
            return;
        };
        if self.homes_fail || self.leaving || self.codex_ended {
            return;
        }
        if let Err(stay) = self.is_free() {
            let why = stay.reason();
            let entry = format!("switch-skipped account={} reason={why}", self.account.id);
            self.store.log(clock::now(), &entry);
            return;
        }
        let named = model.or(home.last_run.model);
        let model = named.or_else(|| self.model.clone());
        // This process has done nothing so far, so its start is no reason against its account.
        self.start.withdraw();
        let (setup, sessions) = (&mut self.setup, self.sessions);
        let model = model.as_deref();
        let picked = launch::for_session(self.adapter, setup, self.store, sessions, chat, model);
        let Some(picked) = picked else {
            return;
        };
        if picked.account.id == self.account.id {
            if self.start.pending() {
                self.start = picked.start;
            }
            return;
        }
        accounts::prepare(self.adapter, picked.account);
        let command = self
            .adapter
            .command(&self.setup.binary, picked.account, self.args);
        match command {
            Ok(command) => self.change(picked, &command, &[]),
            Err(error) => self.cannot_take(picked.account, &error),
        }
        // A later limit may still try that account.
        self.homes_fail = !std::mem::take(&mut self.tried).is_empty();
    }

    /// Waits until Codex has answered the host, then makes sure that it has no chat, such as a subagent of a closed one.
    fn is_free(&mut self) -> Result<(), Stay> {
        let until = Instant::now() + CHECK_WAIT;
        while let Some(why) = self.chats.at_work() {
            // The host's answer to a question would wait behind the request that is waiting here.
            let event = (why == "request").then(|| self.next(Some(until)));
            match event.flatten() {
                None => return Err(Stay::Now(why)),
                Some(Event::Host(line)) => self.waiting.push_back(line),
                Some(Event::Codex(_, Some(line))) => self.codex_said(line),
                Some(Event::Codex(_, None)) => {
                    self.codex_ended = true;
                    return Err(Stay::Now("codex-ended"));
                }
            }
        }
        let loaded = self.ask("thread/loaded/list", json!({}), until)?;
        match whole_list("thread/loaded/list", &loaded)?.is_empty() {
            true => Ok(()),
            false => Err(Stay::Now("open-chat")),
        }
    }

    /// Codex signs in before the host names a model. Move before forwarding that request, never by retrying a turn.
    fn route(&mut self, head: &Head, wanted: &Selection) -> Result<(), String> {
        if matches!(
            head.method.as_deref(),
            Some("turn/start" | "thread/settings/update")
        ) && !head.chat().is_some_and(|id| self.chats.opened(&id))
        {
            return Ok(());
        }
        let own = self.store.load(&self.account.id);
        let now = clock::now();
        let model = Some(wanted.model.as_str());
        if wanted.supported(&own) == Some(true)
            && own.models.refused_at(&wanted.model).is_none()
            && rank::can_continue(&own, model, now)
        {
            return Ok(());
        }
        let usages = self.store.load_all(&self.setup.accounts, self.quota);
        let mut available = launch::candidates(self.setup, &usages, &Default::default());
        available.retain(|candidate| {
            rank::may_have(candidate, model, now) && wanted.supported(candidate.usage) == Some(true)
        });
        if available.is_empty()
            || rank::pick(&available, &self.setup.rules, model, now, &[]) == Some(&self.account.id)
        {
            return Ok(());
        }
        if let Some((_, reset)) = rank::soonest_free(&available, model, now)
            && reset > now
        {
            return Err(format!(
                "You’ve hit your usage limit for this model and effort. Try again at {}.",
                clock::rfc3339(reset)
            ));
        }
        let busy = || {
            "This model and effort require another Codex account. Retry when the app server is idle or open a new session.".to_owned()
        };
        if self.leaving || self.codex_ended || self.chats.kept_by().is_some() {
            return Err(busy());
        }
        let chats = if self.chats.is_empty() {
            self.is_free().map_err(|_| busy())?;
            Vec::new()
        } else {
            if self.chats.at_work().is_some() {
                return Err(busy());
            }
            self.idle_chats().map_err(|_| busy())?
        };
        let chat = head.chat();
        let changing = match head.method.as_deref() {
            Some("turn/start" | "thread/settings/update") => chat.as_deref(),
            _ => None,
        };
        let request = Request { changing, wanted };
        let Some((picked, command)) = self.prepare(Some(request)) else {
            self.tried.clear();
            return Err(busy());
        };
        let target = picked.account;
        self.change(picked, &command, &chats);
        if self.account.id != target.id || self.codex_ended {
            self.tried.clear();
            return Err(busy());
        }
        Ok(())
    }

    /// Whether `chat`, at its limit, can go on on another account.
    fn can_leave(&mut self, chat: &str) -> bool {
        if self.host_ended || self.chats.kept_by().is_some() || !self.chats.opened(chat) {
            return false;
        }
        let now = clock::now();
        let picking = self.sessions.pick(now);
        self.next_account(&picking, now, None).is_some()
    }

    fn next_account(
        &mut self,
        picking: &Picking<'_>,
        now: i64,
        request: Option<Request<'_>>,
    ) -> Option<&'a Account> {
        let mut out = self.tried.clone();
        out.push(self.account.id.clone());
        let model = request
            .map(|r| r.wanted.model.as_str())
            .or(self.model.as_deref());
        loop {
            let account = launch::next_account(
                self.adapter,
                &mut self.setup,
                self.store,
                picking,
                model,
                &out,
                now,
            )?;
            let usage = self.store.load(&account.id);
            let takes_request = request.is_none_or(|r| r.wanted.supported(&usage) == Some(true));
            let keeps_chats = self.chats.selections.iter().all(|(id, selection)| {
                request.is_some_and(|r| r.changing == Some(id.as_str()))
                    || selection.supported(&usage) != Some(false)
            });
            if takes_request && keeps_chats {
                return Some(account);
            }
            out.push(account.id.clone());
        }
    }

    fn show(&mut self, line: &[u8]) {
        let model = self.model.as_deref();
        let view = || self.store.view(self.setup, &self.account.id, model);
        let shown = (self.adapter.rewrite)(line, &view);
        self.write(shown.as_deref().unwrap_or(line));
    }

    fn write(&mut self, line: &[u8]) {
        let written = self.out.write_all(line).and_then(|()| self.out.flush());
        self.host_gone |= written.is_err();
    }

    /// Gives the host what it has yet to get of `chat`, or of all of them, with the reset that holds for the account.
    fn show_held(&mut self, chat: Option<&str>) {
        let ours = |held: &Held| chat.is_none_or(|chat| chat == held.chat);
        let (shown, held) = std::mem::take(&mut self.held).into_iter().partition(ours);
        self.held = held;
        self.show_limit(shown, false);
    }

    /// Gives the host the last lines of these chats. The reset is about now when they can go on.
    fn show_limit(&mut self, held: Vec<Held>, can_go_on: bool) {
        for held in held {
            let view = || {
                let model = self.model.as_deref();
                let now = self.store.view(self.setup, &held.account, model);
                held.view(now, can_go_on)
            };
            let rewrite = |line| (self.adapter.rewrite)(line, &view);
            let shown: Vec<_> = held.lines.iter().map(|line| rewrite(line)).collect();
            for (line, shown) in held.lines.iter().zip(shown) {
                self.write(shown.as_deref().unwrap_or(line));
            }
        }
    }

    /// Goes on as without another account.
    fn stay(&mut self, why: &str) {
        if std::mem::take(&mut self.leaving) {
            let entry = format!("switch-skipped account={} reason={why}", self.account.id);
            self.store.log(clock::now(), &entry);
        }
        self.waited_for.clear();
        self.tried.clear();
        self.show_held(None);
    }

    fn try_to_leave(&mut self) {
        let usage = self.store.load(&self.account.id).of(self.quota);
        if rank::can_continue(&usage, self.model.as_deref(), clock::now()) {
            self.leaving = false;
            let held = std::mem::take(&mut self.held);
            self.show_limit(held, true);
            return;
        }
        // From here on the host's lines wait, so nothing new starts behind an answer.
        match self.idle_chats() {
            Ok(chats) => self.leave(&chats),
            Err(Stay::Now(why)) => {
                self.next_check = Instant::now() + CHECK_EVERY;
                self.waits(why);
            }
            Err(Stay::Always(why)) => {
                self.chats.keep(&why);
                self.stay(&why);
            }
        }
        self.pass_on();
    }

    /// Asks Codex, while everything else but the host's lines goes on.
    fn ask(&mut self, method: &str, params: Value, until: Instant) -> Result<Value, Stay> {
        self.last_id += 1;
        let id = format!("{OWN_ID}{}", self.last_id);
        self.tell(&json!({"id": id, "method": method, "params": params}));
        loop {
            match self.next(Some(until)) {
                None => return Err(Stay::Always(format!("no answer to {method}"))),
                Some(Event::Host(line)) => self.waiting.push_back(line),
                Some(Event::Codex(_, None)) => {
                    self.codex_ended = true;
                    return Err(Stay::Now("codex-ended"));
                }
                Some(Event::Codex(_, Some(line))) => {
                    if Head::of(&line).and_then(|head| head.own_answer()).as_ref() != Some(&id) {
                        self.codex_said(line);
                        continue;
                    }
                    let mut answer: Value = serde_json::from_slice(&line).unwrap_or_default();
                    if answer.get("result").is_some() {
                        return Ok(answer["result"].take());
                    }
                    let why = answer["error"]["message"].as_str().unwrap_or("no result");
                    return Err(Stay::Always(format!("{method}: {why}")));
                }
            }
        }
    }

    fn tell(&self, line: &Value) {
        self.codex.send(format!("{line}\n").into_bytes());
    }

    /// Every chat of the process, once Codex says that nothing runs in any and that each can be opened again.
    fn idle_chats(&mut self) -> Result<Vec<Chat>, Stay> {
        let until = Instant::now() + CHECK_WAIT;
        let loaded = self.ask("thread/loaded/list", json!({}), until)?;
        let ids = whole_list("thread/loaded/list", &loaded)?;
        let ids: Vec<String> = ids
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        let mut parents = HashMap::new();
        for id in &ids {
            if self.chats.left(id) {
                return Err(Stay::Now("closing-chat"));
            }
            let params = json!({"threadId": id, "includeTurns": false});
            let read = self.ask("thread/read", params, until)?;
            let chat = &read["thread"];
            match chat["status"]["type"].as_str() {
                Some("idle" | "systemError") => {}
                Some("active" | "notLoaded") => return Err(Stay::Now("turn")),
                _ => return Err(Stay::Always("thread/read shows no status".into())),
            }
            // Codex writes a chat's file with its first turn, and never one for an ephemeral chat.
            let saved = |path: &str| Path::new(path).exists();
            if chat["ephemeral"] == true || !chat["path"].as_str().is_some_and(saved) {
                return Err(Stay::Now("unsaved-chat"));
            }
            if let Some(parent) = chat["parentThreadId"].as_str() {
                parents.insert(id.clone(), parent.to_owned());
            }
        }
        let mut goals = Vec::new();
        for id in &ids {
            let params = json!({"threadId": id});
            let commands = self.ask("thread/backgroundTerminals/list", params, until)?;
            if !whole_list("thread/backgroundTerminals/list", &commands)?.is_empty() {
                return Err(Stay::Now("background-command"));
            }
            let goal = self.goal(id, until)?;
            if goal.as_ref().is_some_and(|goal| goal["status"] == "active") {
                return Err(Stay::Now("goal"));
            }
            goals.push(goal);
        }
        let mut chats = Vec::new();
        for (id, goal) in ids.iter().zip(goals) {
            // Codex only shows a loaded chat's live settings when it is resumed. For the host, nothing changes.
            let params = json!({"threadId": id, "excludeTurns": true});
            let live = self.ask("thread/resume", params, until)?;
            chats.push(self.chats.chat(id, &parents, goal, live)?);
        }
        match self.chats.at_work() {
            Some(why) => Err(Stay::Now(why)),
            None => in_order(chats),
        }
    }

    /// The chat's goal, null without one, or `None` on an account where goals are turned off.
    fn goal(&mut self, id: &str, until: Instant) -> Result<Option<Value>, Stay> {
        match self.ask("thread/goal/get", json!({"threadId": id}), until) {
            Ok(mut answer) => Ok(Some(answer["goal"].take())),
            Err(Stay::Always(why)) if why.ends_with("goals feature is disabled") => Ok(None),
            Err(stay) => Err(stay),
        }
    }

    /// The next account that can take the chats, with its start recorded and the command for it. It comes before the old process
    /// stops, so an account Codex cannot start on costs nothing.
    fn prepare(&mut self, request: Option<Request<'_>>) -> Option<(Picked<'a>, Command)> {
        loop {
            let now = clock::now();
            let picking = self.sessions.pick(now);
            let account = self.next_account(&picking, now, request)?;
            accounts::prepare(self.adapter, account);
            match self.adapter.command(&self.setup.binary, account, self.args) {
                Ok(command) => {
                    let picked = Picked::new(&picking, self.store, account, false, now);
                    return Some((picked, command));
                }
                Err(error) => self.cannot_take(account, &error),
            }
        }
    }

    fn cannot_take(&mut self, account: &Account, why: &str) {
        let entry = format!("switch-skipped account={} reason=cannot-start", account.id);
        self.store.log(clock::now(), &entry);
        // The host can keep this text, so only the log names the account.
        eprintln!("harness-switch: cannot move to another account: {why}");
        self.tried.push(account.id.clone());
    }

    /// Puts a process on the next account in place of this one, which has nothing left to do.
    fn leave(&mut self, chats: &[Chat]) {
        let Some((next, command)) = self.prepare(None) else {
            self.stay("no-account-left");
            return;
        };
        self.change(next, &command, chats);
    }

    /// Ends this process, starts the next one and opens `chats` there, or here again when that fails.
    fn change(&mut self, next: Picked<'a>, command: &Command, chats: &[Chat]) {
        let (from, to) = (self.account, next.account);
        self.changing = true;
        self.stop();
        if self.told_to_end() {
            return;
        }
        let entry = format!(
            "switch from={} to={} chats={} strategy={}",
            from.id,
            to.id,
            chats.len(),
            self.setup.rules.strategy.name()
        );
        self.store.log(clock::now(), &entry);
        let moved = self.open(next, command, chats, true);
        if let Err(why) = &moved {
            self.cannot_take(to, why);
            self.stop();
            if self.told_to_end() {
                return;
            }
            if let Err(why) = self.go_back(from, chats) {
                eprintln!(
                    "harness-switch: Codex cannot open its chats on their own account again: {why}"
                );
                (self.lost, self.codex_ended) = (true, true);
                return;
            }
        }
        self.changing = false;
        if moved.is_ok() {
            self.leaving = false;
            self.waited_for.clear();
            self.tried.clear();
            let held = std::mem::take(&mut self.held);
            self.show_limit(held, true);
        }
        for question in std::mem::take(&mut self.questions) {
            self.codex_said(question);
        }
    }

    /// Whether this process was told to end, so that no other one starts.
    fn told_to_end(&mut self) -> bool {
        let told = self.signalled.load(Ordering::SeqCst);
        self.codex_ended |= told;
        told
    }

    fn go_back(&mut self, account: &'a Account, chats: &[Chat]) -> Result<(), String> {
        let command = self
            .adapter
            .command(&self.setup.binary, account, self.args)?;
        let now = clock::now();
        let picking = self.sessions.pick(now);
        let picked = Picked::new(&picking, self.store, account, false, now);
        drop(picking);
        self.open(picked, &command, chats, false)
    }

    /// Ends the process's input and waits until it has ended, as Codex does by itself with nothing left to do.
    fn stop(&mut self) {
        self.codex.lines = None;
        let until = Instant::now() + STOP_WAIT;
        while !self.codex_ended {
            match self.next(Some(until)) {
                Some(Event::Host(line)) => self.waiting.push_back(line),
                Some(Event::Codex(_, Some(line))) => self.codex_said(line),
                Some(Event::Codex(_, None)) => self.codex_ended = true,
                None => break,
            }
        }
        while matches!(self.codex.child.try_wait(), Ok(None)) {
            if Instant::now() >= until {
                let entry = format!("switch-forced account={}", self.account.id);
                self.store.log(clock::now(), &entry);
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        self.codex.child.terminate();
    }

    /// Starts a process on the picked account and opens `chats` there as they were.
    fn open(
        &mut self,
        picked: Picked<'a>,
        command: &Command,
        chats: &[Chat],
        sync_goals: bool,
    ) -> Result<(), String> {
        let until = Instant::now() + OPEN_WAIT;
        let stand_in = StandIn::start().map_err(|error| error.to_string())?;
        let number = self.number + 1;
        let events = self.to_events.clone();
        let codex = Codex::start(command, stand_in, &self.forwarder, number, events)
            .map_err(|error| error.to_string())?;
        (self.codex, self.number, self.codex_ended) = (codex, number, false);
        (self.account, self.start) = (picked.account, picked.start);
        self.questions.clear();
        let opened = self.open_chats(chats, until, sync_goals);
        opened.map_err(Stay::reason)
    }

    fn open_chats(&mut self, chats: &[Chat], until: Instant, sync_goals: bool) -> Result<(), Stay> {
        if let Some(params) = self.chats.initialize.clone() {
            self.ask("initialize", params, until)?;
        }
        if self.chats.initialized {
            self.tell(&json!({"method": "initialized"}));
        }
        // Only the account that a v2 subagent started on knows of it. Another one learns that from its file, and an opened chat
        // knows only the subagents that its account knew by then.
        for chat in chats.iter().filter(|chat| chat.owner.is_some()) {
            let params = json!({"threadId": chat.id, "includeTurns": false});
            self.ask("thread/read", params, until)?;
        }
        for chat in chats {
            let owner = chat.owner_in(chats);
            let lent = owner.and_then(|owner| Some((owner, chat.lend(owner)?)));
            if let Some((_, params)) = &lent {
                self.ask("thread/settings/update", params.clone(), until)?;
            }
            let now = self.ask("thread/resume", chat.resume(), until)?;
            let now = self.as_it_was(chat, now, until)?;
            if let Some((owner, _)) = lent {
                let now = self.live(owner, until)?;
                self.as_it_was(owner, now, until)?;
            }
            if let Some(params) = chat.name(&now) {
                self.ask("thread/name/set", params, until)?;
            }
            // A failed move never changes goals on the original account. Reading them again
            // could fail or time out and needlessly lose every chat during recovery.
            if sync_goals {
                let goal = self.goal(&chat.id, until)?.unwrap_or_default();
                if let Some((method, params)) = chat.goal(&goal) {
                    self.ask(method, params, until)?;
                }
            }
        }
        Ok(())
    }

    fn live(&mut self, chat: &Chat, until: Instant) -> Result<Value, Stay> {
        let params = json!({"threadId": chat.id, "excludeTurns": true});
        self.ask("thread/resume", params, until)
    }

    /// Gives an opened chat back the settings that `now` lacks, and returns what it has then.
    fn as_it_was(&mut self, chat: &Chat, mut now: Value, until: Instant) -> Result<Value, Stay> {
        if let Some(params) = chat.restore(&now) {
            self.ask("thread/settings/update", params, until)?;
            now = self.live(chat, until)?;
        }
        // A chat never goes on with other permissions than it had.
        match chat.lost(&now) {
            Some(setting) => Err(Stay::Always(format!("a chat would lose its {setting}"))),
            None => Ok(now),
        }
    }

    fn end(self) -> i32 {
        let Self {
            adapter,
            setup,
            store,
            account,
            start,
            events,
            codex,
            silent,
            lost,
            ..
        } = self;
        // A CLI that still writes finds its stdout closed, as it would without this process between.
        let mut child = codex.child;
        drop((events, codex.lines, codex.ahead));
        let status = child.wait();
        let code = status.as_ref().map_or(1, |&status| proc::exit_code(status));
        let signed_out = || store.load(&account.id).signed_out_at.is_some();
        if silent && code == 1 && !signed_out() {
            refresh::account_now(adapter, setup, store, account);
        }
        // `end_as` may not return, so what this process leaves behind goes first.
        drop(start);
        crate::private::remove_all();
        if lost {
            return 1;
        }
        status.map_or(1, proc::end_as)
    }
}

/// The whole of a list that Codex may give in parts.
fn whole_list<'v>(method: &str, answer: &'v Value) -> Result<&'v Vec<Value>, Stay> {
    let list = answer["data"].as_array();
    list.filter(|_| answer["nextCursor"].is_null())
        .ok_or_else(|| Stay::Always(format!("{method} gives no whole list")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::Pool;

    #[test]
    fn a_host_waits_ten_minutes_for_the_end_of_a_limited_turn_and_no_longer() {
        let start = Instant::now();
        let held = |chat: &str, after: u64| Held {
            chat: chat.into(),
            since: start + Duration::from_secs(after),
            written: 0,
            lines: Vec::new(),
            account: AccountId::new("A"),
            usage: Usage::default(),
        };
        let mut all = vec![held("first", 0), held("second", 1)];
        assert!(overdue(&mut all, start + Duration::from_secs(599)).is_empty());
        let late = overdue(&mut all, start + Duration::from_secs(600));
        assert_eq!(late.len(), 1);
        assert_eq!((&*late[0].chat, &*all[0].chat), ("first", "second"));
    }

    #[test]
    fn a_limit_that_waited_past_midnight_names_the_day_of_its_new_reset() {
        let midnight = clock::unix_from_date(2026, 12, 10);
        let shown = |reset: &str, resets_at: i64, now: i64| {
            let line = json!({"method": "error", "params": {"error": {
                "message": format!("You’ve hit your usage limit. Try again at {reset}."),
                "codexErrorInfo": "usageLimitExceeded"}}});
            let mut usage = Usage::default();
            let full = Window::new(1.0, resets_at);
            usage.windows.insert("primary".into(), full);
            let held = Held {
                chat: "a".into(),
                since: Instant::now(),
                written: midnight - 300,
                lines: Vec::new(),
                account: AccountId::new("A"),
                usage,
            };
            let view = || {
                let view = View {
                    pool: Pool::default(),
                    own: Usage::default(),
                    alone: false,
                    model: None,
                    now,
                };
                held.view(view, true)
            };
            let line = (crate::codex::ADAPTER.rewrite)(line.to_string().as_bytes(), &view);
            let line: Value = serde_json::from_slice(&line.expect("a new time")).expect("json");
            let message = line["params"]["error"]["message"].as_str();
            message.map(|text| text.rsplit_once(" at ").expect("a time").1.to_owned())
        };
        let days_later = midnight + 2 * 86_400 + 3 * 3600 + 4 * 60;
        for (reset, resets_at) in [
            ("Dec 12th, 2026 3:04 AM", days_later),
            ("11:58 PM", midnight - 120),
        ] {
            let after = shown(reset, resets_at, midnight + 60);
            assert_eq!(
                after.as_deref(),
                Some("Dec 10th, 2026 12:01 AM."),
                "{reset}"
            );
            let before = shown(reset, resets_at, midnight - 180);
            assert_eq!(before.as_deref(), Some("11:57 PM."), "{reset}");
        }
    }
}
