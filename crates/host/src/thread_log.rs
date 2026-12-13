use agent_client_protocol::{Error, JsonRpcNotification, v2::schema as acp};
use chrono::{DateTime, Utc};
use collections::HashSet;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// Replays from a given turn: `{"type": "_zed/turn", "turn": 38}`. Turns
/// count from 0.
pub const TURN_REPLAY_CURSOR: &str = "_zed/turn";
/// Replays the last turns: `{"type": "_zed/last_turns", "count": 20}`.
pub const LAST_TURNS_REPLAY_CURSOR: &str = "_zed/last_turns";

/// A Thread's status as the Host reports it. A client must read a status it
/// doesn't know as `Unknown`, so that a newer Host can add statuses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostThreadStatus {
    Running,
    /// A permission prompt or a question waits for a screen to answer it.
    WaitingForYou,
    /// A message failed because the agent needs sign-in. It's sent once a
    /// screen signs in. This counts as stopped.
    NeedsSignIn,
    Stopped,
    /// A Claude usage limit stopped the Thread, and the Host continues it
    /// once the limit resets.
    WaitingForUsageReset,
    #[serde(other)]
    Unknown,
}

/// `_zed/thread_status`: sent to every Attached client after a replay, and
/// whenever the status changes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonRpcNotification)]
#[notification(method = "_zed/thread_status")]
#[serde(rename_all = "camelCase")]
pub struct ThreadStatusNotification {
    pub session_id: acp::SessionId,
    pub status: HostThreadStatus,
    /// While waiting for the usage reset: when the limit resets, once the
    /// Host knows. The Host continues the Thread a little after that.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<DateTime<Utc>>,
    /// While waiting for the usage reset: the Host couldn't find out when
    /// the limit resets, so it won't continue the Thread.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reset_time_unknown: bool,
}

impl ThreadStatusNotification {
    pub fn new(session_id: acp::SessionId, status: HostThreadStatus) -> Self {
        Self {
            session_id,
            status,
            resets_at: None,
            reset_time_unknown: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReplayCursor {
    Turn(usize),
    LastTurns(usize),
}

impl ReplayCursor {
    /// Reads `replayFrom` of a `session/resume` request. `None` means no
    /// replay.
    pub(crate) fn from_resume(params: &Value) -> Result<Option<Self>, Error> {
        let Some(cursor) = params.get("replayFrom").filter(|cursor| !cursor.is_null()) else {
            return Ok(None);
        };
        let number = |field: &str| {
            cursor
                .get(field)
                .and_then(Value::as_u64)
                .and_then(|number| usize::try_from(number).ok())
        };
        let parsed = match cursor.get("type").and_then(Value::as_str) {
            Some("start") => Some(Self::Turn(0)),
            Some(TURN_REPLAY_CURSOR) => number("turn").map(Self::Turn),
            Some(LAST_TURNS_REPLAY_CURSOR) => number("count").map(Self::LastTurns),
            _ => None,
        };
        parsed
            .map(Some)
            .ok_or_else(|| Error::invalid_params().data(format!("unsupported replayFrom {cursor}")))
    }
}

/// Everything an agent reported about one Thread: its history, split into
/// turns, and its current state, which the Host sends after a replay so a
/// page of history never loses state set before it.
///
/// Updates are kept exactly as the agent sent them, unknown fields and
/// `_meta` included.
#[derive(Default)]
pub(crate) struct ThreadLog {
    history: Vec<Value>,
    /// Where each turn starts in `history`. A turn is a user message and
    /// everything until the next one; what comes before the first user
    /// message belongs to the first turn.
    turn_starts: Vec<usize>,
    user_message_ids: HashSet<String>,
    state: Option<Value>,
    config_options: Option<Value>,
    available_commands: Option<Value>,
    usage: Option<Map<String, Value>>,
    session_info: Option<Map<String, Value>>,
    plans: Vec<(Value, Value)>,
    /// Where each `subagent_update` is in `history`.
    subagent_updates: Vec<usize>,
}

impl ThreadLog {
    /// Records the params of one `session/update` notification.
    pub(crate) fn record(&mut self, notification: &Value) {
        let Some(update) = notification.get("update") else {
            return;
        };
        match update.get("sessionUpdate").and_then(Value::as_str) {
            Some("state_update") => {
                self.state = Some(update.clone());
                return;
            }
            // Neither is history: one ends an agent's own replay, the other
            // is only for the moment it's sent.
            Some("replay_complete" | "notice") => return,
            Some("config_option_update") => self.config_options = Some(update.clone()),
            Some("available_commands_update") => self.available_commands = Some(update.clone()),
            Some("usage_update") => patch(self.usage.get_or_insert_default(), update),
            Some("session_info_update") => patch(self.session_info.get_or_insert_default(), update),
            Some("plan_update") => {
                if let Some(plan_id) = update.pointer("/plan/planId") {
                    self.plans.retain(|(id, _)| id != plan_id);
                    self.plans.push((plan_id.clone(), update.clone()));
                }
            }
            Some("plan_removed") => {
                if let Some(plan_id) = update.get("planId") {
                    self.plans.retain(|(id, _)| id != plan_id);
                }
            }
            Some("subagent_update") => self.subagent_updates.push(self.history.len()),
            Some("user_message" | "user_message_chunk") => {
                if let Some(message_id) = update.get("messageId").and_then(Value::as_str)
                    && self.user_message_ids.insert(message_id.to_string())
                    && self.user_message_ids.len() > 1
                {
                    self.turn_starts.push(self.history.len());
                }
            }
            _ => {}
        }
        self.push(notification);
    }

    /// Records the params of one `session/update` of a subagent of this
    /// Thread. It's history in the Thread's current turn, and says nothing
    /// about the Thread's own state.
    pub(crate) fn record_subagent(&mut self, notification: &Value) {
        if announced_subagent(notification).is_some() {
            self.subagent_updates.push(self.history.len());
        }
        self.push(notification);
    }

    fn push(&mut self, notification: &Value) {
        if self.turn_starts.is_empty() {
            self.turn_starts.push(0);
        }
        self.history.push(notification.clone());
    }

    /// Takes the initial state a `session/new` or `session/resume` response
    /// reports.
    pub(crate) fn record_session_response(&mut self, response: &Value) {
        if let Some(config_options) = response.get("configOptions") {
            self.config_options = Some(json!({
                "sessionUpdate": "config_option_update",
                "configOptions": config_options,
            }));
        }
        if let Some(available_commands) = response.get("availableCommands") {
            self.available_commands = Some(json!({
                "sessionUpdate": "available_commands_update",
                "availableCommands": available_commands,
            }));
        }
    }

    /// Every subagent session announced in this Thread, its subagents'
    /// own subagents included.
    pub(crate) fn subagents(&self) -> Vec<acp::SessionId> {
        let mut subagents = Vec::new();
        for index in &self.subagent_updates {
            if let Some(subagent) = self.history.get(*index).and_then(announced_subagent)
                && !subagents.contains(&subagent)
            {
                subagents.push(subagent);
            }
        }
        subagents
    }

    pub(crate) fn turn_count(&self) -> usize {
        self.turn_starts.len()
    }

    /// The turn a replay from `cursor` starts at, and the notifications it
    /// replays: first the announcements of subagents that were announced
    /// before that turn and whose traffic the replay includes, then the
    /// history from that turn.
    pub(crate) fn replay(&self, cursor: ReplayCursor) -> (usize, Vec<Value>, &[Value]) {
        let turn_count = self.turn_count();
        let from_turn = match cursor {
            ReplayCursor::Turn(turn) => turn.min(turn_count),
            ReplayCursor::LastTurns(count) => turn_count.saturating_sub(count),
        };
        let start = self
            .turn_starts
            .get(from_turn)
            .copied()
            .unwrap_or(self.history.len());
        let history = &self.history[start..];
        (
            from_turn,
            self.subagent_announcements(start, history),
            history,
        )
    }

    /// A client drops a subagent's traffic unless the subagent was announced
    /// first, so a replay that starts after an announcement repeats it, with
    /// every change made to it before the replay's start.
    fn subagent_announcements(&self, start: usize, history: &[Value]) -> Vec<Value> {
        let earlier_updates = self
            .subagent_updates
            .iter()
            .take_while(|index| **index < start)
            .filter_map(|index| {
                let notification = self.history.get(*index)?;
                Some((notification.pointer("/update/sessionId")?, notification))
            })
            .collect::<Vec<_>>();
        // A nested subagent's announcement is traffic of its parent, which
        // must be announced too.
        let mut needed = history
            .iter()
            .filter_map(|notification| notification.get("sessionId"))
            .collect::<HashSet<_>>();
        loop {
            let parents = earlier_updates
                .iter()
                .filter(|(subagent, _)| needed.contains(subagent))
                .filter_map(|(_, notification)| notification.get("sessionId"))
                .filter(|parent| !needed.contains(parent))
                .collect::<Vec<_>>();
            if parents.is_empty() {
                break;
            }
            needed.extend(parents);
        }

        let mut announcements: Vec<(Value, Value)> = Vec::new();
        for (subagent, notification) in earlier_updates {
            if !needed.contains(subagent) {
                continue;
            }
            match announcements.iter_mut().find(|(id, _)| *id == *subagent) {
                Some((_, announcement)) => {
                    if let (Some(stored), Some(update)) = (
                        announcement
                            .get_mut("update")
                            .and_then(Value::as_object_mut),
                        notification.get("update"),
                    ) {
                        patch(stored, update);
                    }
                }
                None => announcements.push((subagent.clone(), notification.clone())),
            }
        }
        announcements
            .into_iter()
            .map(|(_, announcement)| announcement)
            .collect()
    }

    /// The latest config options (which include the mode), available
    /// commands, context usage, plans and session info, as `session/update`
    /// params.
    pub(crate) fn snapshot(&self, session_id: &acp::SessionId) -> Vec<Value> {
        self.config_options
            .iter()
            .chain(&self.available_commands)
            .cloned()
            .chain(self.usage.clone().map(Value::Object))
            .chain(self.plans.iter().map(|(_, update)| update.clone()))
            .chain(self.session_info.clone().map(Value::Object))
            .map(|update| json!({"sessionId": session_id, "update": update}))
            .collect()
    }

    /// The latest `state_update`, as `session/update` params.
    pub(crate) fn current_state(&self, session_id: &acp::SessionId) -> Value {
        let state = self
            .state
            .clone()
            .unwrap_or_else(|| json!({"sessionUpdate": "state_update", "state": "idle"}));
        json!({"sessionId": session_id, "update": state})
    }

    pub(crate) fn status(&self) -> HostThreadStatus {
        match self
            .state
            .as_ref()
            .and_then(|state| state.get("state"))
            .and_then(Value::as_str)
        {
            None | Some("idle") => HostThreadStatus::Stopped,
            Some(_) => HostThreadStatus::Running,
        }
    }

    /// The latest value under `key` in the `_meta` of the usage updates.
    pub(crate) fn usage_meta(&self, key: &str) -> Option<&Value> {
        self.usage.as_ref()?.get("_meta")?.get(key)
    }

    /// Marks the Thread idle when no agent runs its session any more, such
    /// as after a Host restart or an agent exit mid-turn. Returns whether
    /// that changed its state.
    pub(crate) fn stop(&mut self) -> bool {
        if self.status() == HostThreadStatus::Stopped {
            return false;
        }
        self.state = Some(json!({"sessionUpdate": "state_update", "state": "idle"}));
        true
    }

    pub(crate) fn session_info(&self, field: &str) -> Option<&Value> {
        self.session_info
            .as_ref()?
            .get(field)
            .filter(|value| !value.is_null())
    }

    /// The `session/resume` response. When there was a replay, its `_meta`
    /// tells the client which turn it started at and how many turns exist,
    /// so it can ask for earlier ones.
    pub(crate) fn resume_response(&self, replayed_from_turn: Option<usize>) -> Value {
        let mut response = Map::new();
        if let Some(config_options) = self
            .config_options
            .as_ref()
            .and_then(|update| update.get("configOptions"))
        {
            response.insert("configOptions".into(), config_options.clone());
        }
        if let Some(available_commands) = self
            .available_commands
            .as_ref()
            .and_then(|update| update.get("availableCommands"))
        {
            response.insert("availableCommands".into(), available_commands.clone());
        }
        if let Some(from_turn) = replayed_from_turn {
            response.insert(
                "_meta".into(),
                json!({"zed": {"replay": {"fromTurn": from_turn, "turnCount": self.turn_count()}}}),
            );
        }
        Value::Object(response)
    }
}

/// The subagent session a `session/update`'s params announce or update.
pub(crate) fn announced_subagent(notification: &Value) -> Option<acp::SessionId> {
    let update = notification.get("update")?;
    if update.get("sessionUpdate").and_then(Value::as_str) != Some("subagent_update") {
        return None;
    }
    let session_id = update.get("sessionId").and_then(Value::as_str)?;
    Some(acp::SessionId::new(session_id))
}

/// Applies an upsert update: each field replaces the stored one, and `_meta`
/// is patched by top-level key, with `null` removing a key.
fn patch(stored: &mut Map<String, Value>, update: &Value) {
    let Some(update) = update.as_object() else {
        return;
    };
    for (key, value) in update {
        match (key.as_str(), value) {
            ("_meta", Value::Object(meta_patch)) => {
                let meta = stored
                    .entry("_meta")
                    .or_insert_with(|| Value::Object(Map::new()));
                if !meta.is_object() {
                    *meta = Value::Object(Map::new());
                }
                if let Value::Object(meta) = meta {
                    for (meta_key, meta_value) in meta_patch {
                        if meta_value.is_null() {
                            meta.remove(meta_key);
                        } else {
                            meta.insert(meta_key.clone(), meta_value.clone());
                        }
                    }
                }
            }
            _ => {
                stored.insert(key.clone(), value.clone());
            }
        }
    }
}
