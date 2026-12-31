//! What a running `codex app-server` holds for its host, read off the lines between the two, so that [`super::drain`] can put
//! another process in its place. Wire shapes come from `codex-rs/app-server-protocol/src/protocol/v2` at `rust-v0.180.0`.
//! `scripts/codex-handoff-probe.py` shows on the real Codex what of a chat comes along by itself.

use std::collections::{HashMap, HashSet};

use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};

use crate::rewrite::{field, string_field};

/// The start of every request id that is the wrapper's own.
pub const OWN_ID: &str = "harness-switch/";

fn has_rollout_path(method: &str, path: &Value) -> bool {
    // Codex treats an empty resume path as omitted.
    !path.is_null() && (method != "thread/resume" || path.as_str() != Some(""))
}

/// The requests that leave nothing in the app server but what goes along with its chats. After any other one, such as a
/// sign-in, a process of the host's or a watched folder, the chats stay where they are.
const CARRIED: [&str; 38] = [
    "account/rateLimitResetCredit/consume",
    "account/rateLimits/read",
    "account/read",
    "config/mcpServer/reload",
    "config/read",
    "configRequirements/read",
    "feedback/upload",
    "initialize",
    "mcpServer/resource/read",
    "mcpServer/tool/call",
    "mcpServerStatus/list",
    "model/list",
    "plugin/installed",
    "skills/list",
    "thread/archive",
    "thread/backgroundTerminals/list",
    "thread/backgroundTerminals/terminate",
    "thread/compact/start",
    "thread/fork",
    "thread/goal/clear",
    "thread/goal/get",
    "thread/goal/set",
    "thread/inject_items",
    "thread/list",
    "thread/loaded/list",
    "thread/name/set",
    "thread/read",
    "thread/resume",
    "thread/revert",
    "thread/sample",
    "thread/settings/update",
    "thread/start",
    "thread/turns/list",
    "thread/unarchive",
    "thread/unsubscribe",
    "turn/interrupt",
    "turn/start",
    "turn/steer",
];

/// What a host opens a chat with and only the app server's memory keeps, such as the host's own MCP servers.
const REPEATED: [&str; 4] = [
    "baseInstructions",
    "config",
    "developerInstructions",
    "personality",
];

/// What a host opens a chat with and Codex saves with the chat or shows among its live settings.
const SAVED: [&str; 18] = [
    "approvalPolicy",
    "approvalsReviewer",
    "beforeTurnId",
    "cwd",
    "dynamicTools",
    "ephemeral",
    "excludeTurns",
    "historyMode",
    "initialTurnsPage",
    "lastTurnId",
    "model",
    "modelProvider",
    "permissions",
    "runtimeWorkspaceRoots",
    "sandbox",
    "serviceTier",
    "threadId",
    "threadSource",
];

/// The live settings that have to be the same after a move, as `thread/resume` answers them, and the name under which
/// `thread/settings/update` takes each. What a chat may do on the machine is among them, and a resume alone loses it.
const SETTINGS: [(&str, Option<&str>); 13] = [
    ("activePermissionProfile", None),
    ("approvalPolicy", Some("approvalPolicy")),
    ("approvalsReviewer", Some("approvalsReviewer")),
    ("collaborationMode", Some("collaborationMode")),
    ("cwd", Some("cwd")),
    ("disabledPluginIds", Some("disabledPluginIds")),
    ("model", Some("model")),
    ("modelProvider", None),
    ("multiAgentMode", None),
    ("reasoningEffort", Some("effort")),
    ("runtimeWorkspaceRoots", None),
    ("sandbox", None),
    ("serviceTier", Some("serviceTier")),
];

/// The settings that a multi-agent v2 subagent does not get from its parent. The first four are saved with it. For the service
/// tier, Codex asks the chat at the top before each request of a subagent, so what a subagent shows of it says nothing.
const NOT_FROM_PARENT: [&str; 5] = [
    "collaborationMode",
    "model",
    "modelProvider",
    "reasoningEffort",
    SERVICE_TIER,
];
const SERVICE_TIER: &str = "serviceTier";

/// The parts of a line that say what it is.
#[derive(Deserialize)]
pub struct Head<'a> {
    #[serde(borrow)]
    id: Option<&'a RawValue>,
    pub method: Option<String>,
    #[serde(borrow)]
    params: Option<&'a RawValue>,
    #[serde(borrow)]
    result: Option<&'a RawValue>,
}

impl<'a> Head<'a> {
    pub fn of(line: &'a [u8]) -> Option<Self> {
        serde_json::from_slice(line).ok()
    }

    /// The id as one text, however its line spells it.
    pub fn id(&self) -> Option<String> {
        let id: Value = serde_json::from_str(self.id?.get()).ok()?;
        Some(id.to_string())
    }

    /// Whether it wants an answer.
    pub fn asks(&self) -> bool {
        self.id.is_some() && self.method.is_some()
    }

    /// The wrapper's own request that this line answers.
    pub fn own_answer(&self) -> Option<String> {
        if self.method.is_some() {
            return None;
        }
        let id: String = serde_json::from_str(self.id?.get()).ok()?;
        id.starts_with(OWN_ID).then_some(id)
    }

    pub fn chat(&self) -> Option<String> {
        string_field(self.params?, "threadId")
    }

    /// The saved chat that this request opens or copies, and the model it names for that.
    pub fn goes_on_with(&self) -> Option<(String, Option<String>)> {
        let method = self.method.as_deref()?;
        let opens = matches!(method, "thread/resume" | "thread/fork");
        let params = self.params.filter(|_| opens && self.id.is_some())?;
        let params: Value = serde_json::from_str(params.get()).ok()?;
        // Codex goes by these before the id.
        if has_rollout_path(method, &params["path"]) || !params["history"].is_null() {
            return None;
        }
        let text = |name: &str| params[name].as_str().map(str::to_owned);
        Some((text("threadId")?, text("model")))
    }

    /// Whether this is work of the model, which only an account that serves the chat brings. A turn can end well without any,
    /// as one that only runs a command of the user's.
    pub fn is_work(&self) -> bool {
        let item = self
            .params
            .filter(|_| self.method.as_deref() == Some("item/completed"))
            .and_then(|params| field(params, "item"));
        let kind = item.and_then(|item| string_field(item, "type"));
        matches!(kind.as_deref(), Some("agentMessage" | "reasoning"))
    }
}

/// A chat's model and effort, after applying any overrides on the request.
#[derive(Clone)]
pub struct Selection {
    pub model: String,
    pub effort: Option<String>,
}

impl Selection {
    pub fn supported(&self, usage: &crate::usage::Usage) -> Option<bool> {
        super::catalog::supports(usage, &self.model, self.effort.as_deref())
    }
}

/// A request of the host's that Codex has yet to answer.
struct Asked {
    custom_provider: bool,
    catalog: Option<super::catalog::Query>,
    selection: Option<Selection>,
    method: String,
    chat: Option<String>,
    repeated: Map<String, Value>,
}

/// Why the chats cannot move.
#[derive(Debug, PartialEq)]
pub enum Stay {
    /// Something still runs, or a chat could not be opened again. That can end.
    Now(&'static str),
    /// This process holds something that would not come along, or Codex does not say what it holds.
    Always(String),
}

impl Stay {
    pub fn reason(self) -> String {
        match self {
            Self::Now(why) => why.to_owned(),
            Self::Always(why) => why,
        }
    }
}

struct Opened {
    custom_provider: bool,
    repeated: Map<String, Value>,
}

#[derive(Default)]
pub struct Chats {
    /// The parameters of the host's `initialize`.
    pub initialize: Option<Value>,
    pub initialized: bool,
    asked: HashMap<String, Asked>,
    pub selections: HashMap<String, Selection>,
    /// Codex's own requests that the host has yet to answer.
    asking: HashSet<String>,
    /// The chats the host opened, with what it opened each with that Codex does not save.
    opened: HashMap<String, Opened>,
    /// The chats the host has left. Codex closes each a while later, which some hosts wait for.
    left: HashSet<String>,
    /// The chats in a turn. Codex can answer the request for a turn before it says that the chat is active.
    running: HashSet<String>,
    /// The first thing from the host that would not come along.
    kept_by: Option<String>,
}

impl Chats {
    fn custom_provider(&self, head: &Head) -> bool {
        let provider = head.params.and_then(|params| {
            string_field(params, "modelProvider")
                .or_else(|| string_field(field(params, "config")?, "model_provider"))
        });
        if let Some(id) = provider {
            return id != "openai";
        }
        head.chat()
            .and_then(|id| self.opened.get(&id))
            .is_some_and(|chat| chat.custom_provider)
    }

    pub fn selection(&self, head: &Head) -> Option<Selection> {
        let method = head.method.as_deref()?;
        if !matches!(
            method,
            "thread/start"
                | "thread/resume"
                | "thread/fork"
                | "turn/start"
                | "thread/settings/update"
        ) || !head.asks()
        {
            return None;
        }
        let params = head.params?;
        let chat = head.chat();
        // On a subscribed resume Codex validates the path itself and ignores model overrides.
        if method == "thread/resume"
            && let Some(id) = chat.as_deref()
            && self.opened(id)
            && !self.left(id)
            && field(params, "history").is_none_or(|value| value.get() == "null")
        {
            return None;
        }
        let previous = chat.and_then(|id| self.selections.get(&id));
        let config = field(params, "config");
        if self.custom_provider(head) {
            return None;
        }
        let settings = field(params, "collaborationMode").and_then(|mode| field(mode, "settings"));
        let model = settings
            .and_then(|s| string_field(s, "model"))
            .or_else(|| string_field(params, "model"))
            .or_else(|| config.and_then(|c| string_field(c, "model")))
            .or_else(|| previous.map(|old| old.model.clone()))?;
        let effort = settings
            .and_then(|s| string_field(s, "reasoning_effort"))
            .or_else(|| string_field(params, "effort"))
            .or_else(|| string_field(params, "reasoningEffort"))
            .or_else(|| config.and_then(|c| string_field(c, "model_reasoning_effort")))
            .or_else(|| previous.filter(|old| old.model == model)?.effort.clone());
        Some(Selection { model, effort })
    }

    pub fn host_said(&mut self, line: &[u8], selection: Option<Selection>) {
        if line.trim_ascii().is_empty() {
            return;
        }
        let Some(head) = Head::of(line) else {
            self.keep("a line that is no request");
            return;
        };
        let Some(method) = &head.method else {
            if let Some(id) = head.id() {
                self.asking.remove(&id);
            }
            return;
        };
        let Some(id) = head.id() else {
            match method.as_str() {
                "initialized" => self.initialized = true,
                other => self.keep(other),
            }
            return;
        };
        if !CARRIED.contains(&method.as_str()) {
            self.keep(method);
        }
        let mut repeated = Map::new();
        let mut custom_provider = false;
        match method.as_str() {
            "initialize" => {
                let params = head.params.map(|raw| serde_json::from_str(raw.get()));
                self.initialize = params.and_then(Result::ok);
            }
            "thread/start" | "thread/resume" | "thread/fork" => {
                custom_provider = self.custom_provider(&head);
                let params = head.params.map(|raw| serde_json::from_str(raw.get()));
                let params: Map<String, Value> = params.and_then(Result::ok).unwrap_or_default();
                for (name, value) in params {
                    if value.is_null()
                        || value == false
                        || (name == "path" && !has_rollout_path(method.as_str(), &value))
                    {
                        continue;
                    } else if REPEATED.contains(&name.as_str()) {
                        repeated.insert(name, value);
                    } else if !SAVED.contains(&name.as_str()) {
                        self.keep(&format!("{method}.{name}"));
                    }
                }
            }
            _ => {}
        }
        let asked = Asked {
            custom_provider,
            catalog: match (method.as_str(), head.params) {
                ("model/list", Some(params)) => serde_json::from_str(params.get()).ok(),
                ("model/list", None) => Some(Default::default()),
                _ => None,
            },
            selection,
            method: method.clone(),
            chat: head.chat(),
            repeated,
        };
        self.asked.insert(id, asked);
    }

    pub fn catalog_query(&self, head: &Head) -> Option<&super::catalog::Query> {
        if head.method.is_some() || head.result.is_none() {
            return None;
        }
        self.asked.get(&head.id()?)?.catalog.as_ref()
    }

    /// Returns the chat that this line opens, unless it is one that the host cannot open by itself later: a subagent, or one
    /// that is never saved.
    pub fn codex_said(&mut self, head: &Head) -> Option<String> {
        let Some(method) = head.method.as_deref() else {
            let asked = self.asked.remove(&head.id()?)?;
            return self.answered(asked, head.result?);
        };
        if let Some(id) = head.id() {
            self.asking.insert(id);
            return None;
        }
        match (method, head.chat()) {
            ("turn/started", Some(chat)) => {
                self.running.insert(chat);
            }
            ("turn/completed", Some(chat)) => {
                self.running.remove(&chat);
            }
            ("thread/closed", Some(chat)) => {
                self.running.remove(&chat);
                self.left.remove(&chat);
                self.opened.remove(&chat);
                self.selections.remove(&chat);
            }
            ("serverRequest/resolved", _) => {
                let params: Value = head
                    .params
                    .and_then(|raw| serde_json::from_str(raw.get()).ok())
                    .unwrap_or_default();
                self.asking.remove(&params["requestId"].to_string());
            }
            _ => {}
        }
        None
    }

    fn answered(&mut self, asked: Asked, result: &RawValue) -> Option<String> {
        if matches!(
            asked.method.as_str(),
            "turn/start" | "thread/settings/update"
        ) && let (Some(chat), Some(selection)) = (&asked.chat, &asked.selection)
            && self.opened(chat)
        {
            self.selections.insert(chat.clone(), selection.clone());
        }
        match (asked.method.as_str(), asked.chat) {
            ("thread/start" | "thread/resume" | "thread/fork", _) => {
                let result: Value = serde_json::from_str(result.get()).unwrap_or_default();
                let thread = &result["thread"];
                let chat = thread["id"].as_str()?;
                self.left.remove(chat);
                let live = result["model"].as_str().map(|model| Selection {
                    model: model.to_owned(),
                    effort: match result.get("reasoningEffort") {
                        Some(value) => value.as_str().map(str::to_owned),
                        None => asked
                            .selection
                            .as_ref()
                            .filter(|s| s.model == model)
                            .and_then(|s| s.effort.clone()),
                    },
                });
                let custom_provider = result["modelProvider"]
                    .as_str()
                    .or_else(|| thread["modelProvider"].as_str())
                    .map_or(asked.custom_provider, |id| id != "openai");
                // Codex ignores what a loaded chat is opened with again.
                let opened = self.opened.entry(chat.to_owned()).or_insert(Opened {
                    custom_provider,
                    repeated: asked.repeated,
                });
                if !opened.custom_provider
                    && let Some(selected) = live.or(asked.selection)
                {
                    self.selections.insert(chat.to_owned(), selected);
                }
                let own = thread["parentThreadId"].is_null() && thread["ephemeral"] != true;
                return own.then(|| chat.to_owned());
            }
            ("thread/unsubscribe", Some(chat)) => {
                self.left.insert(chat);
            }
            ("turn/start" | "thread/compact/start", Some(chat)) => {
                self.running.insert(chat);
            }
            _ => {}
        }
        None
    }

    pub fn keep(&mut self, what: &str) {
        self.kept_by.get_or_insert_with(|| what.to_owned());
    }

    /// What from the host would not come along.
    pub fn kept_by(&self) -> Option<&str> {
        self.kept_by.as_deref()
    }

    /// Whether the host has no chat here, has asked for none and has done nothing that would not come along.
    pub fn is_empty(&self) -> bool {
        let opens = |asked: &Asked| {
            matches!(
                asked.method.as_str(),
                "thread/start" | "thread/resume" | "thread/fork"
            )
        };
        self.kept_by.is_none() && self.opened.is_empty() && !self.asked.values().any(opens)
    }

    /// Whether the host opened this chat, and not Codex for a subagent.
    pub fn opened(&self, chat: &str) -> bool {
        self.opened.contains_key(chat)
    }

    pub fn left(&self, chat: &str) -> bool {
        self.left.contains(chat)
    }

    /// Why the lines so far say that something is open. Codex has to be asked about the rest.
    pub fn at_work(&self) -> Option<&'static str> {
        if !self.running.is_empty() {
            Some("turn")
        } else if !self.asking.is_empty() {
            Some("question")
        } else if !self.asked.is_empty() {
            Some("request")
        } else {
            None
        }
    }

    /// What to open `chat` with again. A subagent's chat works with the MCP servers of the chat it came from.
    fn repeated(
        &self,
        chat: &str,
        parents: &HashMap<String, String>,
    ) -> Option<Map<String, Value>> {
        if let Some(own) = self.opened.get(chat) {
            return Some(own.repeated.clone());
        }
        let mut from = parents.get(chat)?;
        for _ in 0..parents.len() {
            if let Some(own) = self.opened.get(from) {
                let config = own.repeated.get_key_value("config");
                return Some(
                    config
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .into_iter()
                        .collect(),
                );
            }
            from = parents.get(from)?;
        }
        None
    }

    /// One loaded chat from Codex's own answers, once all of them say that it can move.
    pub fn chat(
        &self,
        id: &str,
        parents: &HashMap<String, String>,
        goal: Option<Value>,
        live: Value,
    ) -> Result<Chat, Stay> {
        let Some(repeated) = self.repeated(id, parents) else {
            return Err(Stay::Now("chat-not-from-host"));
        };
        // Without these nobody could tell whether the chat may do more than before.
        if !live["sandbox"].is_object() || live["approvalPolicy"].is_null() {
            return Err(Stay::Always("thread/resume shows no permissions".into()));
        }
        let v2_subagent = live["thread"]["canAcceptDirectInput"] == false;
        Ok(Chat {
            id: id.to_owned(),
            owner: parents.get(id).filter(|_| v2_subagent).cloned(),
            repeated,
            goal,
            live,
        })
    }
}

/// A chat as the old app server had it.
#[derive(Debug, PartialEq)]
pub struct Chat {
    pub id: String,
    /// The parent of a multi-agent v2 subagent. Codex opens one only under its open parent, with the settings that has then,
    /// and takes no setting for it afterwards.
    pub owner: Option<String>,
    repeated: Map<String, Value>,
    /// Null without a goal, `None` when the account did not say.
    goal: Option<Value>,
    live: Value,
}

/// The chats in an order in which Codex can open them again: a v2 subagent after its parent.
pub fn in_order(mut chats: Vec<Chat>) -> Result<Vec<Chat>, Stay> {
    let mut ordered: Vec<Chat> = Vec::new();
    while !chats.is_empty() {
        let (next, later): (Vec<_>, _) = chats.into_iter().partition(|chat| {
            let owner = chat.owner.as_ref();
            owner.is_none_or(|owner| ordered.iter().any(|open| open.id == *owner))
        });
        if next.is_empty() {
            return Err(Stay::Now("closed-parent"));
        }
        ordered.extend(next);
        chats = later;
    }
    let stuck = |chat: &Chat| {
        let owner = chat.owner_in(&ordered);
        owner.is_some_and(|owner| !chat.can_open_under(owner))
    };
    if ordered.iter().any(stuck) {
        return Err(Stay::Now("subagent-settings"));
    }
    Ok(ordered)
}

/// The parameters of the `thread/settings/update` that gives `chat` the settings `wanted` in place of `now`.
fn update(chat: &str, wanted: &Value, now: &Value, except: &[&str]) -> Option<Value> {
    let differs = |name: &&str| wanted[*name] != now[*name];
    let mut params: Map<String, Value> = SETTINGS
        .iter()
        .filter(|(shown, _)| differs(shown) && !except.contains(shown))
        .filter_map(|(shown, taken)| Some(((*taken)?.to_owned(), wanted[*shown].clone())))
        .collect();
    if ["sandbox", "activePermissionProfile"].iter().any(differs) {
        // Codex takes one of the two, and the profile decides the sandbox.
        match wanted["activePermissionProfile"]["id"].as_str() {
            Some(profile) => params.insert("permissions".into(), json!(profile)),
            None => params.insert("sandboxPolicy".into(), wanted["sandbox"].clone()),
        };
    }
    if params.is_empty() {
        return None;
    }
    params.insert("threadId".into(), json!(chat));
    Some(params.into())
}

/// The workspace folders `roots` of a chat after its folder changes from `old` to `new`, as Codex changes them along.
fn roots_after(roots: &Value, old: &Value, new: &Value) -> Value {
    let Some(roots) = roots.as_array().filter(|_| old != new) else {
        return roots.clone();
    };
    let mut after: Vec<Value> = Vec::new();
    for root in roots {
        let root = if root == old { new } else { root };
        if !after.contains(root) {
            after.push(root.clone());
        }
    }
    after.into()
}

impl Chat {
    pub fn owner_in<'c>(&self, chats: &'c [Chat]) -> Option<&'c Chat> {
        let owner = self.owner.as_ref()?;
        chats.iter().find(|chat| chat.id == *owner)
    }

    /// The parameters of the `thread/settings/update` that gives `owner` the settings this subagent has to be opened with.
    pub fn lend(&self, owner: &Chat) -> Option<Value> {
        update(&owner.id, &self.live, &owner.live, &NOT_FROM_PARENT)
    }

    /// Whether this subagent gets all of its settings when `owner` has what [`Self::lend`] gives it, and `owner` gets its own
    /// back after that. Otherwise neither the next account nor the old one could open the subagent as it was.
    fn can_open_under(&self, owner: &Chat) -> bool {
        // Codex takes no setting for an owner that is a v2 subagent itself.
        if owner.owner.is_some() && self.lend(owner).is_some() {
            return false;
        }
        let (own, owners) = (&self.live, &owner.live);
        let roots = "runtimeWorkspaceRoots";
        let lent = roots_after(&owners[roots], &owners["cwd"], &own["cwd"]);
        let back = roots_after(&lent, &own["cwd"], &owners["cwd"]);
        lent == own[roots]
            && back == owners[roots]
            && own["multiAgentMode"] == owners["multiAgentMode"]
    }

    /// The parameters of the `thread/resume` that opens it.
    pub fn resume(&self) -> Value {
        let mut params = self.repeated.clone();
        params.insert("threadId".into(), json!(self.id));
        params.insert("excludeTurns".into(), json!(true));
        params.into()
    }

    /// The parameters of the `thread/settings/update` that gives it back what `now` lacks.
    pub fn restore(&self, now: &Value) -> Option<Value> {
        if self.owner.is_some() {
            return None;
        }
        update(&self.id, &self.live, now, &[])
    }

    /// The first setting that is not as it was.
    pub fn lost(&self, now: &Value) -> Option<&'static str> {
        let counts = |shown: &&str| self.owner.is_none() || *shown != SERVICE_TIER;
        let mut settings = SETTINGS.iter().map(|(shown, _)| *shown).filter(counts);
        settings.find(|shown| self.live[*shown] != now[*shown])
    }

    /// The parameters of the `thread/name/set` that a name needs, which each account keeps for itself.
    pub fn name(&self, now: &Value) -> Option<Value> {
        let name = &self.live["thread"]["name"];
        (name.is_string() && *name != now["thread"]["name"])
            .then(|| json!({"threadId": self.id, "name": name}))
    }

    /// The request that gives the account the chat's goal, or takes away one from earlier, when its goal `now` is another.
    /// Codex refuses both for a multi-agent v2 subagent, so on the way back to its own account it needs none.
    pub fn goal(&self, now: &Value) -> Option<(&'static str, Value)> {
        let goal = self.goal.as_ref()?;
        let same = |key: &&str| goal[*key] == now[*key];
        if ["objective", "status", "tokenBudget"].iter().all(same) {
            return None;
        }
        if goal.is_null() {
            return Some(("thread/goal/clear", json!({"threadId": self.id})));
        }
        let mut params = json!({
            "threadId": self.id,
            "objective": goal["objective"],
            "status": goal["status"],
        });
        if !goal["tokenBudget"].is_null() {
            params["tokenBudget"] = goal["tokenBudget"].clone();
        }
        Some(("thread/goal/set", params))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(chats: &mut Chats, id: u32, method: &str, params: Value) {
        let line = json!({"id": id, "method": method, "params": params});
        let line = line.to_string();
        let selection = chats.selection(&Head::of(line.as_bytes()).expect("a request"));
        chats.host_said(line.as_bytes(), selection);
    }

    fn say(chats: &mut Chats, line: Value) {
        chats.codex_said(&Head::of(line.to_string().as_bytes()).expect("a line"));
    }

    fn open(chats: &mut Chats, id: u32, chat: &str, params: Value) {
        ask(chats, id, "thread/start", params);
        say(chats, json!({"id": id, "result": {"thread": {"id": chat}}}));
    }

    fn live(sandbox: Value) -> Value {
        json!({"sandbox": sandbox, "approvalPolicy": "never", "model": "m", "thread": {"id": "a", "name": "n"}})
    }

    #[test]
    fn provider_scope_ends_when_the_chat_closes() {
        let mut chats = Chats::default();
        let routes = |chats: &Chats, id: &str| {
            let line = json!({"id": 9, "method":"turn/start","params":{"threadId":id,"model":"m"}})
                .to_string();
            chats
                .selection(&Head::of(line.as_bytes()).expect("turn"))
                .is_some()
        };
        open(
            &mut chats,
            1,
            "a",
            json!({"config":{"model_provider":"custom"}}),
        );
        open(&mut chats, 2, "b", json!({"model":"m"}));
        assert!(!routes(&chats, "a"));
        assert!(routes(&chats, "b"));
        say(
            &mut chats,
            json!({"method":"thread/closed","params":{"threadId":"a"}}),
        );
        open(&mut chats, 3, "a", json!({"model":"m"}));
        assert!(routes(&chats, "a"));
    }

    #[test]
    fn only_a_successful_change_affects_what_the_next_turn_needs() {
        let mut chats = Chats::default();
        open(
            &mut chats,
            1,
            "a",
            json!({"model":"m","config":{"model_reasoning_effort":"ultra"}}),
        );
        let next = |chats: &Chats| {
            let line = br#"{"id":4,"method":"turn/start","params":{"threadId":"a"}}"#;
            let turn = chats
                .selection(&Head::of(line).expect("a turn"))
                .expect("a model");
            (turn.model, turn.effort)
        };
        let change = json!({"threadId":"a","model":"n","effort":"high"});
        ask(&mut chats, 2, "thread/settings/update", change.clone());
        say(
            &mut chats,
            json!({"id":2,"error":{"code":-1,"message":"invalid"}}),
        );
        assert_eq!(next(&chats), ("m".into(), Some("ultra".into())));
        ask(&mut chats, 3, "thread/settings/update", change);
        say(&mut chats, json!({"id":3,"result":{}}));
        assert_eq!(next(&chats), ("n".into(), Some("high".into())));
    }

    #[test]
    fn something_is_open_from_the_hosts_request_until_codex_is_done_with_it() {
        let mut chats = Chats::default();
        open(&mut chats, 1, "a", json!({}));
        assert_eq!(chats.at_work(), None);
        ask(&mut chats, 2, "turn/start", json!({"threadId": "a"}));
        assert_eq!(chats.at_work(), Some("request"));
        say(&mut chats, json!({"id": 2, "result": {"turn": {}}}));
        assert_eq!(chats.at_work(), Some("turn"), "before Codex starts it");
        let turn = |method| json!({"method": method, "params": {"threadId": "a"}});
        say(&mut chats, turn("turn/started"));
        let question = json!({"id": 0, "method": "item/tool/call", "params": {"threadId": "a"}});
        say(&mut chats, question.clone());
        say(&mut chats, turn("turn/completed"));
        assert_eq!(chats.at_work(), Some("question"));
        chats.host_said(br#"{"id":0,"result":{}}"#, None);
        assert_eq!(chats.at_work(), None);
        say(&mut chats, question);
        say(
            &mut chats,
            json!({"method": "serverRequest/resolved", "params": {"threadId": "a", "requestId": 0}}),
        );
        assert_eq!(chats.at_work(), None);
        ask(&mut chats, 3, "turn/start", json!({"threadId": "a"}));
        say(
            &mut chats,
            json!({"id": 3, "error": {"code": 1, "message": "no"}}),
        );
        assert_eq!(chats.at_work(), None, "a refused turn never starts");
    }

    #[test]
    fn only_a_saved_chat_of_the_hosts_own_gets_a_home_and_only_the_models_work_counts() {
        let mut chats = Chats::default();
        for (thread, own) in [
            (json!({"id": "a", "parentThreadId": null}), true),
            (json!({"id": "a", "parentThreadId": "b"}), false),
            (json!({"id": "a", "ephemeral": true}), false),
        ] {
            ask(&mut chats, 1, "thread/resume", json!({"threadId": "a"}));
            let line = json!({"id": 1, "result": {"thread": thread}}).to_string();
            let opened = chats.codex_said(&Head::of(line.as_bytes()).expect("a line"));
            assert_eq!(opened, own.then(|| "a".to_owned()), "{thread}");
        }
        for (kind, works) in [
            ("agentMessage", true),
            ("reasoning", true),
            ("userMessage", false),
            ("commandExecution", false),
        ] {
            let params = json!({"threadId": "a", "item": {"type": kind}});
            let line = json!({"method": "item/completed", "params": params}).to_string();
            let head = Head::of(line.as_bytes()).expect("a line");
            assert_eq!(head.is_work(), works, "{kind}");
        }
    }

    #[test]
    fn history_resume_still_selects_its_model_even_with_an_open_id() {
        let mut chats = Chats::default();
        open(&mut chats, 1, "a", json!({"model":"m"}));
        let line = br#"{"id":2,"method":"thread/resume","params":{"threadId":"a","history":[],"model":"n"}}"#;
        let head = Head::of(line).expect("resume");
        assert_eq!(chats.selection(&head).expect("history model").model, "n");
    }

    #[test]
    fn a_request_that_opens_another_chat_than_its_id_says_names_none() {
        let named = |line: Value| {
            let line = line.to_string();
            Head::of(line.as_bytes()).expect("a line").goes_on_with()
        };
        let chat = |model: Option<&str>| Some(("a".to_owned(), model.map(str::to_owned)));
        for (method, params, expected) in [
            ("thread/resume", json!({"threadId": "a"}), chat(None)),
            (
                "thread/fork",
                json!({"threadId": "a", "model": "m"}),
                chat(Some("m")),
            ),
            (
                "thread/resume",
                json!({"threadId": "a", "path": "/p"}),
                None,
            ),
            ("thread/read", json!({"threadId": "a"}), None),
        ] {
            let line = json!({"id": 1, "method": method, "params": params});
            assert_eq!(named(line), expected, "{method} {params}");
        }
    }

    #[test]
    fn an_id_is_the_same_however_a_line_spells_it() {
        let mut chats = Chats::default();
        chats.host_said(br#"{"id":"\u0061","method":"model/list"}"#, None);
        say(&mut chats, json!({"id": "a", "result": {}}));
        assert_eq!(chats.at_work(), None);
    }

    #[test]
    fn what_would_not_come_along_keeps_the_chats() {
        for (line, by) in [
            (
                json!({"id": 1, "method": "process/spawn"}),
                Some("process/spawn"),
            ),
            (json!({"method": "exit"}), Some("exit")),
            (
                json!({"id": 1, "method": "thread/start", "params": {"experimentalRawEvents": true}}),
                Some("thread/start.experimentalRawEvents"),
            ),
            (
                json!({"id": 1, "method": "thread/resume", "params": {"threadId": "a", "path": "/p"}}),
                Some("thread/resume.path"),
            ),
            (
                json!({"id": 1, "method": "thread/start", "params": {"experimentalRawEvents": false, "environments": null}}),
                None,
            ),
            (json!({"method": "initialized"}), None),
            (json!([1]), Some("a line that is no request")),
        ] {
            let mut chats = Chats::default();
            chats.host_said(line.to_string().as_bytes(), None);
            assert_eq!(chats.kept_by(), by, "{line}");
        }
    }

    #[test]
    fn a_chat_opens_again_with_what_the_host_first_opened_it_with() {
        let mut chats = Chats::default();
        let first = json!({"config": {"mcp_servers.x": {"url": "u"}}, "cwd": "/w", "developerInstructions": "d"});
        open(&mut chats, 1, "a", first);
        ask(
            &mut chats,
            2,
            "thread/resume",
            json!({"threadId": "a", "config": {}}),
        );
        say(
            &mut chats,
            json!({"id": 2, "result": {"thread": {"id": "a"}}}),
        );
        let parents = HashMap::from([("kid".into(), "a".into()), ("lost".into(), "gone".into())]);
        let resume = |id| {
            let chat = chats.chat(id, &parents, None, live(json!({"type": "readOnly"})));
            chat.map(|chat| chat.resume())
        };
        let config = json!({"mcp_servers.x": {"url": "u"}});
        assert_eq!(
            resume("a"),
            Ok(
                json!({"threadId": "a", "excludeTurns": true, "config": config, "developerInstructions": "d"})
            )
        );
        assert_eq!(
            resume("kid"),
            Ok(json!({"threadId": "kid", "excludeTurns": true, "config": config}))
        );
        assert_eq!(resume("lost"), Err(Stay::Now("chat-not-from-host")));
    }

    #[test]
    fn a_chat_gets_its_sandbox_back_or_counts_as_not_moved() {
        let mut chats = Chats::default();
        open(&mut chats, 1, "a", json!({}));
        let chat = |live| chats.chat("a", &HashMap::new(), None, live);
        let own = json!({"type": "workspaceWrite", "networkAccess": false});
        let mut opened = live(json!({"type": "dangerFullAccess"}));
        let moved = chat(live(own.clone())).expect("a chat");
        assert_eq!(moved.lost(&opened), Some("sandbox"));
        assert_eq!(
            moved.restore(&opened),
            Some(json!({"threadId": "a", "sandboxPolicy": own}))
        );
        opened["sandbox"] = own.clone();
        assert_eq!((moved.lost(&opened), moved.restore(&opened)), (None, None));

        let mut profiled = live(own);
        profiled["activePermissionProfile"] = json!({"id": ":workspace"});
        let moved = chat(profiled).expect("a chat");
        assert_eq!(
            moved.restore(&opened),
            Some(json!({"threadId": "a", "permissions": ":workspace"}))
        );
        assert!(matches!(chat(json!({"model": "m"})), Err(Stay::Always(_))));
    }

    #[test]
    fn a_v2_subagent_opens_after_its_parent_and_with_its_own_permissions() {
        let mut chats = Chats::default();
        open(&mut chats, 1, "root", json!({}));
        let parents = HashMap::from([
            ("leaf".to_owned(), "kid".to_owned()),
            ("kid".to_owned(), "root".to_owned()),
        ]);
        let chat = |id: &str, sandbox: &str, model: &str| {
            let mut live = live(json!({"type": sandbox}));
            live["model"] = json!(model);
            live["thread"]["canAcceptDirectInput"] = json!(id == "root");
            chats.chat(id, &parents, None, live).expect("a chat")
        };
        let ids = |chats: Result<Vec<Chat>, Stay>| {
            chats.map(|chats| chats.into_iter().map(|chat| chat.id).collect::<Vec<_>>())
        };
        let (leaf, kid) = (chat("leaf", "readOnly", "s"), chat("kid", "readOnly", "s"));
        let root = chat("root", "dangerFullAccess", "m");
        assert_eq!(
            kid.lend(&root),
            Some(json!({"threadId": "root", "sandboxPolicy": {"type": "readOnly"}}))
        );
        assert_eq!(kid.lend(&chat("root", "readOnly", "m")), None);
        assert_eq!(
            ids(in_order(vec![leaf, kid, root])),
            Ok(["root", "kid", "leaf"].map(str::to_owned).to_vec())
        );

        let closed = in_order(vec![chat("kid", "readOnly", "s")]);
        assert_eq!(closed, Err(Stay::Now("closed-parent")));
        let stuck = in_order(vec![
            chat("root", "readOnly", "m"),
            chat("kid", "readOnly", "s"),
            chat("leaf", "dangerFullAccess", "s"),
        ]);
        assert_eq!(stuck, Err(Stay::Now("subagent-settings")));
    }

    #[test]
    fn a_v2_subagent_waits_when_its_parent_cannot_lend_it_its_folders() {
        let mut chats = Chats::default();
        open(&mut chats, 1, "root", json!({}));
        let parents = HashMap::from([("kid".to_owned(), "root".to_owned())]);
        let chat = |id: &str, roots: &[&str]| {
            let mut live = live(json!({"type": "readOnly"}));
            live["cwd"] = json!(roots[0]);
            live["runtimeWorkspaceRoots"] = json!(roots);
            live["thread"]["canAcceptDirectInput"] = json!(id == "root");
            chats.chat(id, &parents, None, live).expect("a chat")
        };
        for (root, kid, opens) in [
            (&["/a", "/b"][..], &["/a", "/b"][..], true),
            (&["/c", "/b"], &["/a", "/b"], true),
            (&["/b"], &["/a", "/b"], false),
            (&["/a"], &["/a", "/b"], false),
            // It would get its folders, but the parent would lose one of its own.
            (&["/b", "/a"], &["/a"], false),
        ] {
            let ordered = in_order(vec![chat("root", root), chat("kid", kid)]);
            let stay = ordered.err();
            let expected = (!opens).then_some(Stay::Now("subagent-settings"));
            assert_eq!(stay, expected, "{root:?} {kid:?}");
        }
    }

    #[test]
    fn the_service_tier_of_a_v2_subagent_is_that_of_the_chat_at_the_top() {
        let mut chats = Chats::default();
        open(&mut chats, 1, "root", json!({}));
        let parents = HashMap::from([("kid".to_owned(), "root".to_owned())]);
        let chat = |id: &str, tier: Value| {
            let mut live = live(json!({"type": "readOnly"}));
            live["serviceTier"] = tier;
            live["thread"]["canAcceptDirectInput"] = json!(id == "root");
            chats.chat(id, &parents, None, live).expect("a chat")
        };
        let (root, kid) = (chat("root", json!("priority")), chat("kid", Value::Null));
        assert_eq!(kid.lend(&root), None);
        assert_eq!(
            (kid.restore(&root.live), kid.lost(&root.live)),
            (None, None)
        );
        assert_eq!(root.lost(&kid.live), Some("serviceTier"));
    }

    #[test]
    fn a_name_and_a_goal_go_along_and_a_missing_goal_only_when_it_is_known() {
        let mut chats = Chats::default();
        open(&mut chats, 1, "a", json!({}));
        let chat = |goal| {
            let live = live(json!({"type": "readOnly"}));
            let chat = chats.chat("a", &HashMap::new(), goal, live);
            chat.expect("a chat")
        };
        let goal = json!({"objective": "o", "status": "usageLimited", "tokenBudget": null, "tokensUsed": 5});
        let clear = ("thread/goal/clear", json!({"threadId": "a"}));
        assert_eq!(chat(Some(Value::Null)).goal(&goal), Some(clear));
        assert_eq!(chat(Some(Value::Null)).goal(&Value::Null), None);
        assert_eq!(chat(None).goal(&goal), None, "goals are off");
        let chat = chat(Some(goal.clone()));
        assert_eq!(chat.goal(&goal), None, "it is there");
        let unnamed = json!({"thread": {"name": null}});
        assert_eq!(
            chat.name(&unnamed),
            Some(json!({"threadId": "a", "name": "n"}))
        );
        assert_eq!(chat.name(&json!({"thread": {"name": "n"}})), None);
        let set = json!({"threadId": "a", "objective": "o", "status": "usageLimited"});
        for old in [
            Value::Null,
            json!({"objective": "o", "status": "paused", "tokenBudget": null}),
        ] {
            assert_eq!(chat.goal(&old), Some(("thread/goal/set", set.clone())));
        }
    }

    #[test]
    fn a_chat_the_host_left_counts_as_left_until_codex_closes_it() {
        let mut chats = Chats::default();
        open(&mut chats, 1, "a", json!({}));
        ask(
            &mut chats,
            2,
            "thread/unsubscribe",
            json!({"threadId": "a"}),
        );
        say(
            &mut chats,
            json!({"id": 2, "result": {"status": "unsubscribed"}}),
        );
        assert!(chats.left("a"));
        say(
            &mut chats,
            json!({"method": "thread/closed", "params": {"threadId": "a"}}),
        );
        assert!(!chats.left("a") && !chats.opened("a"));
    }
}
