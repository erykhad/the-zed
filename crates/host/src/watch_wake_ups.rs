//! Watch wake-ups. Polling GitHub stays in the Zed app (ADR 0011): an app
//! that sees new events on a watched pull request asks the Host to wake the
//! Thread holding the Watch. Every app with a window open for the project
//! polls, so the Host remembers each event it handled, saved with the
//! Thread's record, and wakes the Thread once per event.

use crate::{AgentId, Host, ThreadKey, pull_requests::PullRequestRef, records::Records, respond};
use agent_client_protocol::{
    Error, JsonRpcRequest, JsonRpcResponse, UntypedMessage,
    v2::{Responder, schema as acp},
};
use anyhow::Result;
use collections::{HashMap, HashSet};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use util::ResultExt as _;

pub const WATCH_WAKE_UP_METHOD: &str = "_zed/watch_wake_up";

/// The events the Host handled, per Thread and pull request.
pub(crate) type HandledWatchEvents =
    HashMap<ThreadKey, HashMap<PullRequestRef, HashSet<WatchEvent>>>;

/// A GitHub event that wakes a Thread watching a pull request.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WatchEvent {
    /// A new comment in a Review Conversation, by its GitHub node id.
    ReviewComment { id: String },
    /// A check that failed on the pull request's head commit. The same check
    /// failing on another commit is another event.
    #[serde(rename_all = "camelCase")]
    FailedCheck { head_sha: String, name: String },
}

/// `_zed/watch_wake_up`: wakes the Thread that watches `pullRequest` with
/// `prompt`, a message about `events`. The Host sends it right away if the
/// Thread is stopped, and otherwise puts it in the Thread's queue.
///
/// If the Host already handled any of `events`, it sends nothing and answers
/// `already_handled` with those events, so that the app sends a new wake-up
/// about the rest alone.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_zed/watch_wake_up", response = WatchWakeUpResponse)]
#[serde(rename_all = "camelCase")]
pub struct WatchWakeUpRequest {
    pub session_id: acp::SessionId,
    pub pull_request: PullRequestRef,
    pub events: Vec<WatchEvent>,
    pub prompt: Vec<acp::ContentBlock>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonRpcResponse)]
pub struct WatchWakeUpResponse {
    pub outcome: WatchWakeUpOutcome,
    /// With `already_handled`, the events the Host handled before.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub handled: Vec<WatchEvent>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchWakeUpOutcome {
    /// Sent to the agent.
    Sent,
    /// Put in the Thread's queue.
    Queued,
    AlreadyHandled,
}

impl Host {
    /// Answers `_zed/watch_wake_up`. Gives the responder back for any other
    /// method.
    pub(crate) fn handle_watch_wake_up_request(
        &self,
        agent_id: &AgentId,
        request: &UntypedMessage,
        responder: Responder,
    ) -> Option<Responder> {
        if request.method() != WATCH_WAKE_UP_METHOD {
            return Some(responder);
        }
        let result = serde_json::from_value::<WatchWakeUpRequest>(request.params().clone())
            .map_err(|error| Error::invalid_params().data(error.to_string()))
            .and_then(|wake_up| {
                let thread_key = ThreadKey {
                    agent_id: agent_id.clone(),
                    session_id: wake_up.session_id.clone(),
                };
                // Sent verbatim, so that fields the Host doesn't know reach
                // the agent.
                let prompt = request.params()["prompt"].clone();
                self.wake_up(&thread_key, wake_up, prompt)
            })
            .and_then(|response| Ok(serde_json::to_value(response)?));
        respond(responder, result);
        None
    }

    fn wake_up(
        &self,
        thread_key: &ThreadKey,
        wake_up: WatchWakeUpRequest,
        prompt: Value,
    ) -> Result<WatchWakeUpResponse, Error> {
        if wake_up.events.is_empty() || wake_up.prompt.is_empty() {
            return Err(Error::invalid_params().data("A wake-up needs events and a message"));
        }
        {
            let mut state = self.state();
            let state = &mut *state;
            let watching = state
                .thread_github_mut(thread_key)?
                .watches
                .iter()
                .any(|watch| watch.pull_request == wake_up.pull_request && watch.is_active());
            if !watching {
                return Err(Error::invalid_params().data("The Thread doesn't watch it"));
            }
            let handled_events = state
                .handled_watch_events
                .entry(thread_key.clone())
                .or_default()
                .entry(wake_up.pull_request.clone())
                .or_default();
            let handled = wake_up
                .events
                .iter()
                .filter(|event| handled_events.contains(event))
                .cloned()
                .collect::<Vec<_>>();
            if !handled.is_empty() {
                return Ok(WatchWakeUpResponse {
                    outcome: WatchWakeUpOutcome::AlreadyHandled,
                    handled,
                });
            }
            for event in wake_up.events {
                self.0
                    .records
                    .save_watch_event(thread_key, &wake_up.pull_request, &event);
                handled_events.insert(event);
            }
        }
        let params = json!({"sessionId": thread_key.session_id, "prompt": prompt});
        let outcome = if self.send_or_queue_host_message(thread_key, params)? {
            WatchWakeUpOutcome::Sent
        } else {
            WatchWakeUpOutcome::Queued
        };
        Ok(WatchWakeUpResponse {
            outcome,
            handled: Vec::new(),
        })
    }

    pub(crate) fn restore_watch_events(&self, saved: HandledWatchEvents) {
        self.state().handled_watch_events = saved;
    }
}

impl Records {
    fn save_watch_event(
        &self,
        thread_key: &ThreadKey,
        pull_request: &PullRequestRef,
        event: &WatchEvent,
    ) {
        if self.database.is_none() {
            return;
        }
        let row = (|| {
            Ok::<_, serde_json::Error>((
                thread_key.agent_id.as_str().to_string(),
                thread_key.session_id.to_string(),
                serde_json::to_string(pull_request)?,
                serde_json::to_string(event)?,
            ))
        })();
        let Some(row) = row.log_err() else {
            return;
        };
        self.write("a handled Watch event", move |connection| {
            connection.exec_bound(
                "INSERT OR IGNORE INTO host_watch_events(agent_id, session_id, pull_request, event)
                VALUES (?1, ?2, ?3, ?4)",
            )?(row)
        });
    }

    pub(crate) fn load_watch_events(&self) -> Result<HandledWatchEvents> {
        let mut handled = HandledWatchEvents::default();
        let Some(database) = &self.database else {
            return Ok(handled);
        };
        let rows = database.select::<(String, String, String, String)>(
            "SELECT agent_id, session_id, pull_request, event FROM host_watch_events",
        )?()?;
        for (agent_id, session_id, pull_request, event) in rows {
            let thread_key = ThreadKey {
                agent_id: AgentId::from(agent_id.as_str()),
                session_id: acp::SessionId::new(session_id),
            };
            handled
                .entry(thread_key)
                .or_default()
                .entry(serde_json::from_str(&pull_request)?)
                .or_default()
                .insert(serde_json::from_str(&event)?);
        }
        Ok(handled)
    }
}
