//! Before a start and for `status`, asks Codex and Antigravity for each stale account's usage (`Adapter::check`). A start
//! with just one Codex account asks only when its sign-in is unsure. Claude Code is asked only about accounts that are
//! signed out, in doubt or never seen signed in. The CLI itself also lists each account's models (`Adapter::models`) and
//! says how the session to resume last ran, when nobody read whether its account refused the model.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io;
use std::thread;
use std::time::{Duration, SystemTime};

use crate::adapter::{Adapter, SignIn, Signal};
use crate::config::{Account, CliSetup};
use crate::proc::{self, Output};
use crate::sessions::{Home, LastRun, Unread};
use crate::store::Store;
use crate::usage::{Models, Quota, Usage};
use crate::{claude, clock, codex, launch, observe, rank};

pub const STALE_AFTER: i64 = 600;
const WAIT: Duration = Duration::from_secs(20);

/// Whether it takes a check to tell that the account is signed in.
pub fn unsure(adapter: &Adapter, account: &Account, usage: &Usage) -> bool {
    usage.signed_out_at.is_some()
        || usage.in_doubt()
        || (usage.never_signed_in() && account.is_added(adapter))
}

/// Checks every account of `setup` that needs it, is not disabled and whose latest reading or check is older than
/// [`STALE_AFTER`], and lists the models of those whose list is due, all in parallel. Also asks what the last run of the
/// session at `home` left open.
pub fn stale(adapter: &Adapter, setup: &CliSetup, store: &Store, home: Option<&Home>) {
    stale_inner(adapter, setup, store, home, Caller::Start);
}

pub(crate) fn stale_for_status(adapter: &Adapter, setup: &CliSetup, store: &Store) {
    stale_inner(adapter, setup, store, None, Caller::Status);
}

fn try_lock_codex_usage(store: &Store, account: &Account) -> io::Result<Option<fs::File>> {
    let path = store
        .file(&account.id)
        .with_file_name("usage-refresh")
        .join(account.id.as_str());
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(error)) => Err(error),
    }
}

pub(crate) fn stale_codex_windows(
    setup: &CliSetup,
    store: &Store,
    account: &Account,
) -> io::Result<()> {
    let Some(attempt) = try_lock_codex_usage(store, account)? else {
        return Ok(());
    };
    let last = attempt.metadata()?;
    if last.len() != 0
        && last
            .modified()?
            .elapsed()
            .is_ok_and(|age| age.as_secs() < STALE_AFTER as u64)
    {
        return Ok(());
    }

    let now = clock::now();
    let usage = store.load(&account.id);
    if usage.disabled()
        || (usage.updated_at == 0 && usage.signed_in_at.is_none())
        || unsure(&codex::ADAPTER, account, &usage)
        || account.cordon
        || account.ends_at.is_some_and(|end| end <= now)
        || usage.unpaid.is_some()
        || rank::free_at(&usage, None, now).is_some()
        || !usage.windows.values().any(|window| {
            window
                .observed_at
                .is_none_or(|at| !(0..STALE_AFTER).contains(&now.saturating_sub(at)))
                || (!window.is_unused() && window.resets_at <= now)
        })
    {
        return Ok(());
    }

    // The marker paces attempts even when the CLI gives no sample or an older wrapper replaces the usage file.
    attempt.set_len(1)?;
    attempt.set_modified(SystemTime::now())?;
    account_now(&codex::ADAPTER, setup, store, account);
    Ok(())
}

fn stale_codex_for_status(setup: &CliSetup, store: &Store, account: &Account) -> io::Result<()> {
    let Some(_lock) = try_lock_codex_usage(store, account)? else {
        return Ok(());
    };
    // Another status may have finished its check since the first cache read.
    let usage = store.load(&account.id);
    if !usage.disabled() && stale_at(&usage, clock::now()) {
        account_now(&codex::ADAPTER, setup, store, account);
    }
    Ok(())
}

fn stale_at(usage: &Usage, now: i64) -> bool {
    // One from later than now is from a clock that was ahead, so nobody knows how old it is.
    !(0..STALE_AFTER).contains(&(now - usage.updated_at))
}

/// Like [`stale`], but also lists models and checks unread session state when the pool has only one account, because a
/// remote caller can refuse to start when that sole account lacks the requested model.
pub fn stale_with_models(adapter: &Adapter, setup: &CliSetup, store: &Store, home: Option<&Home>) {
    stale_inner(adapter, setup, store, home, Caller::Remote);
}

#[derive(PartialEq, Eq)]
enum Caller {
    Start,
    Remote,
    Status,
}

fn stale_inner(
    adapter: &Adapter,
    setup: &CliSetup,
    store: &Store,
    home: Option<&Home>,
    caller: Caller,
) {
    let list_single_account = caller == Caller::Remote;
    let lock_usage = caller == Caller::Status && adapter.name == codex::ADAPTER.name;
    let now = clock::now();
    thread::scope(|scope| {
        for account in &setup.accounts {
            let usage = store.load(&account.id);
            if usage.disabled() {
                continue;
            }
            let open = home
                .filter(|_| list_single_account || setup.accounts.len() > 1)
                .filter(|home| {
                    left_open(
                        adapter,
                        setup,
                        store,
                        home,
                        account,
                        &usage.models,
                        list_single_account,
                    )
                });
            if adapter.last_turn.is_none()
                && open.is_some_and(|home| last_run(home).model.is_some())
            {
                // Without a list its CLI would not have known that the account lacks the model, so now it can list them.
                let _ = store.list_again(&account.id);
            }
            // In this order, because a new list can end an earlier refusal.
            let models = move || {
                if let Some(home) = open {
                    last_turn(adapter, setup, store, account, home);
                }
                due_models(adapter, setup, store, account, list_single_account);
            };
            let unsure = unsure(adapter, account, &usage);
            let checks = stale_at(&usage, now) && (adapter.check.reports_usage || unsure);
            let check = move || {
                if lock_usage {
                    if let Err(error) = stale_codex_for_status(setup, store, account) {
                        eprintln!("harness-switch: cannot refresh Codex usage: {error}");
                    }
                } else {
                    account_now(adapter, setup, store, account);
                }
            };
            if checks && unsure {
                scope.spawn(move || {
                    check();
                    // Only now can it be known that the account has no sign-in to list models with.
                    models();
                });
                continue;
            }
            if checks {
                scope.spawn(check);
            }
            scope.spawn(models);
        }
    });
}

fn last_run(home: &Home) -> LastRun {
    let known = home.known.as_ref();
    known
        .map(|known| known.last_run.clone())
        .unwrap_or_default()
}

/// Whether nobody read the session's last run, which was on this account, and how that went can change where the next one goes.
/// An account can refuse a model that is on its list, so a CLI that keeps the last turn is asked for it with a list too, but
/// not when the session would stay at home either way. A CLI that keeps none can only list its models.
fn left_open(
    adapter: &Adapter,
    setup: &CliSetup,
    store: &Store,
    home: &Home,
    account: &Account,
    models: &Models,
    list_single_account: bool,
) -> bool {
    let LastRun { model, unread } = last_run(home);
    let model = model.as_deref();
    if unread.is_none_or(|unread| unread.account != account.id) {
        return false;
    }
    let refused = model.is_some_and(|model| models.refused_at(model).is_some());
    refused
        || match adapter.last_turn {
            Some(_) => {
                list_single_account
                    || home.is_not(&account.id)
                    || another_may_have(setup, store, account, model)
            }
            None => models.known.is_none() || models.unlisted,
        }
}

fn another_may_have(
    setup: &CliSetup,
    store: &Store,
    account: &Account,
    model: Option<&str>,
) -> bool {
    let usages = store.load_all(&setup.accounts, store.quota(model));
    let cands = launch::candidates(setup, &usages, &BTreeMap::new());
    let mut others = cands.iter().filter(|cand| *cand.id != account.id);
    others.any(|cand| rank::may_have(cand, model, clock::now()))
}

/// Records whether the account refused or served the model of the session's last turn. The CLI has that on file, so no prompt
/// runs for it.
fn last_turn(adapter: &Adapter, setup: &CliSetup, store: &Store, account: &Account, home: &Home) {
    let (Some(asks), LastRun { model, unread }) = (&adapter.last_turn, last_run(home)) else {
        return;
    };
    let answered = |output: &Output| (asks.ended)(output).is_some();
    let stdin = (asks.stdin)(home.session());
    let output = ask(adapter, setup, account, asks.args, &stdin, answered);
    let Some(((began, end), Unread { since, .. })) = (asks.ended)(&output).zip(unread) else {
        return;
    };
    // An earlier turn says nothing of the last run, which can have failed before it began one. A later sign-in can be another
    // account's.
    let is_earlier = began < since;
    let began = began / 1000;
    let signed_in_at = store.load(&account.id).signed_in_at;
    if is_earlier || signed_in_at.is_some_and(|at| at > began) {
        return;
    }
    match end {
        Signal::ModelRefused { model } => {
            observe::refuse_model(store, account, &model, began);
            let mut home = home.clone();
            home.last_run.model = Some(model);
            home.leave_word();
        }
        Signal::TurnEnd => observe::serve_model(store, &account.id, model.as_deref()),
        _ => {}
    }
}

/// Lists the account's models if that is due and it is not signed out. A check that could not tell is no reason against it:
/// `agy` has no usage to report for some accounts that are signed in. For local starts an account alone in its pool gets
/// every start anyway; remote checks pass `list_single_account = true` so a missing model is refused up front.
fn due_models(
    adapter: &Adapter,
    setup: &CliSetup,
    store: &Store,
    account: &Account,
    list_single_account: bool,
) {
    let Some(list) = &adapter.models else {
        return;
    };
    let before = store.load(&account.id);
    let needs_rows = adapter.name == codex::ADAPTER.name
        && before.models.known.is_some()
        && !before.models.unlisted
        && before.models.codex_rows.is_empty();
    if (!list_single_account && setup.accounts.len() < 2)
        || (!needs_rows && before.models.ask_again_at > clock::now())
        || before.signed_out_at.is_some()
    {
        return;
    }
    let answered = |output: &Output| (list.listed)(output).is_some();
    let output = ask(adapter, setup, account, list.args, list.stdin, answered);
    // After a login while the CLI answered, the answer can be from before it.
    if store.load(&account.id).signed_in_at != before.signed_in_at {
        return;
    }
    let listed = (list.listed)(&output).unwrap_or_default();
    let rows = if adapter.name == codex::ADAPTER.name && !listed.is_empty() {
        codex::catalog_rows(&output)
    } else {
        Vec::new()
    };
    if let Err(error) = store.record_catalog(&account.id, listed, rows, clock::now()) {
        eprintln!("harness-switch: cannot record the models: {error}");
    }
}

/// What the CLI prints on this account, or nothing when it cannot start.
fn ask(
    adapter: &Adapter,
    setup: &CliSetup,
    account: &Account,
    args: &[&str],
    stdin: &str,
    answered: impl Fn(&Output) -> bool,
) -> Output {
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    match adapter.command(&setup.binary, account, &args) {
        Ok(command) => proc::ask(&command, stdin, WAIT, answered).unwrap_or_default(),
        Err(error) => {
            eprintln!("harness-switch: {error}");
            Output::default()
        }
    }
}

/// Checks one account. Returns whether the CLI reported usage. Either way the attempt counts as the account's latest
/// reading, so an account that is signed out or offline is not asked again on every launch.
pub fn account_now(adapter: &Adapter, setup: &CliSetup, store: &Store, account: &Account) -> bool {
    let check = &adapter.check;
    let store = store.asking(&account.id);
    // Codex tells the sign-in first. When the usage never comes, no output is left to read it from.
    let heard = Cell::new(None);
    let answered = |output: &Output| {
        heard.set((check.sign_in)(output));
        if adapter.name == codex::ADAPTER.name {
            codex::told_all(output)
        } else {
            heard.get().is_some()
        }
    };
    // Only the internal token refresh checks the account without the
    // caller's settings. An explicit auth status follows normal launch rules.
    let args = if adapter.name == claude::ADAPTER.name
        && !claude::is_default_home(&account.home)
        && account.home.join("setup-token").is_file()
    {
        &["--setting-sources", "", "auth", "status"][..]
    } else {
        check.args
    };
    let output = ask(adapter, setup, account, args, check.stdin, answered);
    let sign_in = (check.sign_in)(&output).or(heard.get());
    record_check(adapter, &store, account, sign_in, &output)
}

/// Records what a check told, in the store from [`Store::asking`]. Returns whether that was usage.
fn record_check(
    adapter: &Adapter,
    store: &Store,
    account: &Account,
    sign_in: Option<SignIn>,
    output: &Output,
) -> bool {
    let mut recorded = Ok(());
    if sign_in == Some(SignIn::Works) {
        // Before the usage, which takes the mark off a signed-out account too, but leaves its old models.
        recorded = store.confirm_sign_in(&account.id, clock::now());
    }
    let mut reported = false;
    if adapter.name == codex::ADAPTER.name {
        if let Some(usage) = codex::checked_usage(output) {
            observe::record(store, account, usage, Quota::Main);
            reported = true;
        }
    } else if adapter.check.reports_usage {
        for line in output.stdout.split(|&byte| byte == b'\n') {
            let signal = (adapter.classify)(line);
            reported |= matches!(
                signal,
                Signal::Usage(_) | Signal::Rejected(_) | Signal::FullUsage { .. }
            );
            observe::record(store, account, signal, Quota::Main);
        }
    }
    if reported {
        return true;
    }
    if sign_in == Some(SignIn::Gone) {
        let gone = Signal::SignedOut { session: None };
        observe::record(store, account, gone, Quota::Main);
    } else if adapter.check.reports_usage || unsure(adapter, account, &store.load(&account.id)) {
        recorded = recorded.and_then(|()| store.checked(&account.id, clock::now()));
    }
    if let Err(error) = recorded {
        eprintln!("harness-switch: cannot record the check: {error}");
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch::Scratch;
    use crate::usage::{AccountId, UsageUpdate, Window};
    use crate::{antigravity, claude};

    /// What is true of the account, whoever knows it.
    #[derive(Debug, Clone, Copy, PartialEq)]
    struct Truth {
        signed_in: bool,
        used: f64,
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Change {
        /// `harness-switch account add`.
        Login,
        /// The same, but given up, so nobody knows whether it signed in. Here it did not.
        LoginGivenUp,
        /// Here it did.
        LoginGivenUpLate,
        /// With the CLI itself.
        LoginElsewhere,
        /// The same, and then a session on the account reports usage.
        LoginSeen,
        Loss,
        /// A session on the account says that it is signed out.
        LossSeen,
        /// A session on the account fails and does not say why.
        LossSuspected,
        /// The same for want of a network. The account is as it was.
        FalseAlarm,
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Step {
        Change,
        Ask(usize),
        /// The provider looks at the account.
        Read(usize),
        Answer(usize),
        /// The CLI ends without an answer.
        Fail(usize),
    }

    /// Every way to run both at once that keeps the order within each.
    fn merged(a: &[Step], b: &[Step]) -> Vec<Vec<Step>> {
        let ([first_a, rest_a @ ..], [first_b, rest_b @ ..]) = (a, b) else {
            return vec![[a, b].concat()];
        };
        let after = |first: &Step, rest: Vec<Vec<Step>>| {
            let first = *first;
            rest.into_iter()
                .map(move |rest| [vec![first], rest].concat())
        };
        after(first_a, merged(rest_a, b))
            .chain(after(first_b, merged(a, rest_b)))
            .collect()
    }

    /// Two checks and the change. The first check is asked first.
    fn orders() -> Vec<Vec<Step>> {
        let check = |n| {
            [
                vec![Step::Ask(n), Step::Read(n), Step::Answer(n)],
                vec![Step::Ask(n), Step::Fail(n)],
            ]
        };
        let mut orders = Vec::new();
        for (first, second) in check(0)
            .iter()
            .flat_map(|a| check(1).map(|b| (a.clone(), b)))
        {
            for checks in merged(&first[1..], &second) {
                let checks = [vec![Step::Ask(0)], checks].concat();
                orders.extend(merged(&checks, &[Step::Change]));
            }
        }
        orders
    }

    fn week(used: f64) -> UsageUpdate {
        let mut week = Window::new(used, clock::now() + 86_400);
        week.minutes = Some(7 * 24 * 60);
        UsageUpdate {
            windows: [("primary".to_owned(), week)].into(),
            blocked_until: None,
        }
    }

    /// What the check of each CLI prints then.
    fn output(adapter: &Adapter, truth: Truth) -> Output {
        let (stdout, stderr) = match (adapter.name, truth.signed_in) {
            ("claude", signed_in) => (serde_json::json!({"loggedIn": signed_in}).to_string(), ""),
            ("codex", signed_in) => {
                let account = signed_in.then(|| serde_json::json!({"type": "chatgpt"}));
                let account = serde_json::json!({
                    "id": 2, "result": {"account": account, "requiresOpenaiAuth": true}});
                let window = &week(truth.used).windows["primary"];
                let limits = serde_json::json!({"primary": {
                    "usedPercent": window.used * 100.0, "windowDurationMins": window.minutes,
                    "resetsAt": window.resets_at}});
                let usage = serde_json::json!({"id": 4, "result": {"rateLimits": limits}});
                let answers = if signed_in {
                    format!("{account}\n{usage}\n")
                } else {
                    format!("{account}\n")
                };
                (answers, "")
            }
            (_, true) => (
                include_str!("../tests/fixtures/antigravity_usage.json").to_owned(),
                "",
            ),
            (_, false) => (String::new(), "Please sign in to view account usage"),
        };
        Output {
            stdout: stdout.into_bytes(),
            stderr: stderr.into(),
        }
    }

    /// Goes through `order` and says what is wrong with the record at the end.
    fn wrong_after(
        adapter: &Adapter,
        store: &Store,
        account: &Account,
        start: Truth,
        change: Change,
        order: &[Step],
    ) -> Option<String> {
        let id = &account.id;
        let mut truth = start;
        let mut asked = [None, None];
        let mut read = [None, None];
        let position = |wanted| order.iter().position(|step| *step == wanted);
        let told_at = position(Step::Change);
        let asked_after =
            |time: Option<usize>| (0..2).filter(move |&n| position(Step::Ask(n)) > time);
        // Only a check that asks after such a change can tell what it did, also when it did nothing.
        let leaves_open = matches!(
            change,
            Change::LoginGivenUp
                | Change::LoginGivenUpLate
                | Change::LossSuspected
                | Change::FalseAlarm
        );
        for (at, step) in order.iter().enumerate() {
            match *step {
                Step::Ask(n) => asked[n] = Some(store.asking(id)),
                Step::Read(n) => read[n] = Some(truth),
                Step::Answer(n) | Step::Fail(n) => {
                    let output = read[n].map(|truth| output(adapter, truth));
                    let output = output.unwrap_or_default();
                    let sign_in = (adapter.check.sign_in)(&output);
                    let before = store.load(id);
                    let store = asked[n].as_ref().expect("asked before");
                    record_check(adapter, store, account, sign_in, &output);
                    let after = store.load(id);
                    let is_outdated = leaves_open
                        && told_at < Some(at)
                        && !asked_after(told_at).any(|later| later == n);
                    let is_back = before.signed_out_at.is_some() && after.signed_out_at.is_none();
                    if is_outdated && (is_back || after.windows != before.windows) {
                        return Some(format!("an outdated answer counts, {after:?}"));
                    }
                }
                Step::Change => {
                    let tell = |signal| observe::record(store, account, signal, Quota::Main);
                    match change {
                        Change::LoginGivenUp | Change::FalseAlarm => {}
                        Change::Loss | Change::LossSeen | Change::LossSuspected => {
                            truth.signed_in = false;
                        }
                        _ => {
                            truth = Truth {
                                signed_in: true,
                                used: 0.1,
                            }
                        }
                    }
                    match change {
                        Change::Login => store.confirm_sign_in(id, clock::now()).expect("login"),
                        Change::LoginGivenUp | Change::LoginGivenUpLate => {
                            store.expire(id).expect("no login");
                        }
                        Change::LoginSeen => tell(Signal::Usage(week(truth.used))),
                        Change::LossSeen => tell(Signal::SignedOut { session: None }),
                        Change::LossSuspected | Change::FalseAlarm => tell(Signal::Unauthenticated),
                        Change::LoginElsewhere | Change::Loss => {}
                    }
                }
            }
        }

        let settled_from = told_at.filter(|_| leaves_open || truth != start);
        let is_answered = asked_after(settled_from).any(|n| read[n].is_some());
        let was_told = matches!(change, Change::Login | Change::LoginSeen | Change::LossSeen);
        let usage = store.load(id);
        if (is_answered || was_told) && usage.signed_out_at.is_none() != truth.signed_in {
            return Some(format!("the sign-in, {usage:?}"));
        }
        if adapter.name == "codex"
            && (is_answered || change == Change::LoginSeen)
            && truth.signed_in
            && (usage.windows["primary"].used - truth.used).abs() > 0.001
        {
            return Some(format!("the usage, {usage:?}"));
        }
        // Then the next start has to ask. A failed session says nothing new of an account that no start uses.
        let is_open = match change {
            Change::LoginGivenUp | Change::LoginGivenUpLate => true,
            Change::LossSuspected | Change::FalseAlarm => usage.signed_out_at.is_none(),
            _ => false,
        };
        (is_open && asked_after(told_at).next().is_none() && usage.updated_at != 0)
            .then(|| format!("no check is due, {usage:?}"))
    }

    /// A check that was asked after the last change settles what is true if it got an answer, and so does a change that we
    /// are told of. Whatever comes in later from before then must not undo it. After a change that leaves open what is true, an
    /// answer from before can only take the account out. The record is wrong at first where a change from before all of this
    /// went unseen.
    #[test]
    fn two_checks_and_a_change_leave_the_right_record_in_every_order() {
        let orders = orders();
        assert_eq!(orders.len(), 145);
        let dir = Scratch::new("every-order");
        let changes = [
            Change::Login,
            Change::LoginGivenUp,
            Change::LoginGivenUpLate,
            Change::LoginElsewhere,
            Change::LoginSeen,
            Change::Loss,
            Change::LossSeen,
            Change::LossSuspected,
            Change::FalseAlarm,
        ];
        let try_all = |adapter: &Adapter, change: Change| {
            let store = Store::new(&dir, adapter.name);
            let account = Account::new(AccountId::new(format!("{change:?}")), dir.join("home"));
            let mut wrong = Vec::new();
            for (recorded, signed_in) in
                [(true, true), (true, false), (false, true), (false, false)]
            {
                for order in &orders {
                    let (id, then) = (&account.id, clock::now() - 700);
                    let _ = std::fs::remove_file(store.file(id));
                    store.update(id, week(0.5), then).expect("a reading");
                    if !recorded {
                        store.sign_out(id, then).expect("signed out");
                    }
                    let start = Truth {
                        signed_in,
                        used: 0.2,
                    };
                    let found = wrong_after(adapter, &store, &account, start, change, order);
                    wrong.extend(found.map(|what| {
                        format!(
                            "{}, recorded as signed in: {recorded}, {start:?}, {change:?} in {order:?}: {what}",
                            adapter.name
                        )
                    }));
                }
            }
            wrong
        };
        // `agy` on Windows never tells that nobody is signed in.
        let adapters = [&codex::ADAPTER, &claude::ADAPTER, &antigravity::ADAPTER];
        let adapters = &adapters[..if cfg!(windows) { 2 } else { 3 }];
        let wrong: Vec<String> = thread::scope(|scope| {
            let runs: Vec<_> = adapters
                .iter()
                .flat_map(|adapter| changes.map(|change| (*adapter, change)))
                .map(|(adapter, change)| scope.spawn(move || try_all(adapter, change)))
                .collect();
            runs.into_iter()
                .flat_map(|run| run.join().expect("run"))
                .collect()
        });
        assert!(
            wrong.is_empty(),
            "{} orders:\n{}",
            wrong.len(),
            wrong.join("\n")
        );
    }
}
