//! Each Thread's message queue, kept on the Host so that it keeps draining
//! while nothing is Attached and every client sees and edits the same one.
//!
//! A message a client sends while its Thread is busy waits in the queue, and
//! the Host sends the next one when a turn ends. Stop pauses the queue for
//! every client, and the next message any client sends resumes it, as in the
//! Paired Devices API. The queue is saved with the Thread's record, and a
//! restarted Host restores every queue paused, so that it never sends a
//! message by itself after a crash.

use crate::{
    ClientId, Host, HostState, RunningAgent, ThreadKey, records::Records, respond, session_id,
};
use agent_client_protocol::{
    Error, ErrorCode, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, UntypedMessage,
    v2::{Responder, schema as acp},
};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::VecDeque, sync::Arc};
use util::ResultExt as _;

pub const MESSAGE_QUEUE_METHOD: &str = "_zed/message_queue";
pub const EDIT_QUEUED_MESSAGE_METHOD: &str = "_zed/edit_queued_message";
pub const REMOVE_QUEUED_MESSAGE_METHOD: &str = "_zed/remove_queued_message";
pub const RESUME_MESSAGE_QUEUE_METHOD: &str = "_zed/resume_message_queue";

/// `_zed/message_queue`: the messages waiting in a Thread's queue. Sent to a
/// client that Attaches, before the resume response, and to every Attached
/// client whenever the queue changes.
///
/// A `session/prompt` that the Host queues is answered right away with
/// `_meta.zed.queuedMessageId`, the message's id in this queue. Its
/// `messageId` is a placeholder no session update carries: the agent gives
/// the message its own id when the Host sends it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonRpcNotification)]
#[notification(method = "_zed/message_queue")]
#[serde(rename_all = "camelCase")]
pub struct MessageQueueNotification {
    pub session_id: acp::SessionId,
    pub messages: Vec<QueuedMessage>,
    /// Whether the queue waits instead of sending when a turn ends, such as
    /// after Stop or a Host restart. The next message any client sends, or
    /// `_zed/resume_message_queue`, resumes it.
    pub paused: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueuedMessage {
    /// Unique within the Thread's queue.
    pub id: u64,
    pub content: Vec<acp::ContentBlock>,
}

/// `_zed/edit_queued_message`: replaces the content of a queued message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_zed/edit_queued_message", response = MessageQueueResponse)]
#[serde(rename_all = "camelCase")]
pub struct EditQueuedMessageRequest {
    pub session_id: acp::SessionId,
    pub id: u64,
    pub content: Vec<acp::ContentBlock>,
}

/// `_zed/remove_queued_message`: takes a message out of the queue unsent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_zed/remove_queued_message", response = MessageQueueResponse)]
#[serde(rename_all = "camelCase")]
pub struct RemoveQueuedMessageRequest {
    pub session_id: acp::SessionId,
    pub id: u64,
}

/// `_zed/resume_message_queue`: resumes a paused queue without sending a new
/// message. An idle Thread sends its next queued message right away.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_zed/resume_message_queue", response = MessageQueueResponse)]
#[serde(rename_all = "camelCase")]
pub struct ResumeMessageQueueRequest {
    pub session_id: acp::SessionId,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonRpcResponse)]
pub struct MessageQueueResponse {}

#[derive(Default)]
pub(crate) struct MessageQueue {
    messages: VecDeque<QueuedPrompt>,
    paused: bool,
    next_id: u64,
    /// A message sent to the agent that it hasn't answered yet. Until it
    /// does, the Thread counts as busy, so nothing else is sent meanwhile.
    in_flight: Option<InFlight>,
    /// Whether the agent reported work since it last reported idle, so that
    /// an idle state repeated after a resume isn't taken for a turn's end.
    turn_in_progress: bool,
}

/// A queued message: the `session/prompt` params a client sent, kept
/// verbatim so that fields the Host doesn't know reach the agent.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct QueuedPrompt {
    id: u64,
    params: Value,
}

struct InFlight {
    /// The queued message the Host sent itself, put back if sending fails.
    /// `None` for a client's message sent straight away.
    queued: Option<QueuedPrompt>,
    /// Whether the agent reported work since the message was sent. A turn
    /// can end before the agent's answer arrives.
    saw_work: bool,
}

impl MessageQueue {
    fn notification(&self, session_id: &acp::SessionId) -> UntypedMessage {
        let messages = self
            .messages
            .iter()
            .map(|message| {
                json!({
                    "id": message.id,
                    "content": message.params.get("prompt").cloned().unwrap_or(json!([])),
                })
            })
            .collect::<Vec<_>>();
        UntypedMessage {
            method: MESSAGE_QUEUE_METHOD.into(),
            params: json!({"sessionId": session_id, "messages": messages, "paused": self.paused}),
        }
    }

    fn push(&mut self, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.messages.push_back(QueuedPrompt { id, params });
        id
    }

    /// Puts back a message whose sending failed, where it was.
    fn put_back(&mut self, prompt: QueuedPrompt) {
        let index = self
            .messages
            .iter()
            .position(|queued| queued.id > prompt.id)
            .unwrap_or(self.messages.len());
        self.messages.insert(index, prompt);
    }

    fn message_mut(&mut self, id: u64) -> Result<&mut QueuedPrompt, Error> {
        self.messages
            .iter_mut()
            .find(|message| message.id == id)
            .ok_or_else(|| no_queued_message(id))
    }
}

fn no_queued_message(id: u64) -> Error {
    Error::new(
        ErrorCode::RESOURCE_NOT_FOUND,
        format!("There's no queued message {id}"),
    )
}

/// Whether a turn ending this way should hold back the queue, as the agent
/// panel does: the next message would likely fail the same way.
fn holds_back_queue(idle_update: &Value) -> bool {
    matches!(
        idle_update.get("stopReason").and_then(Value::as_str),
        Some("max_tokens" | "refusal" | "error")
    )
}

impl HostState {
    /// Whether the agent reports no foreground work for the Thread. Read from
    /// the agent's own state, since a Thread's status can say more.
    fn agent_idle(&self, thread_key: &ThreadKey) -> bool {
        self.threads.get(thread_key).is_some_and(|thread| {
            thread
                .log
                .current_state(&thread_key.session_id)
                .pointer("/update/state")
                .and_then(Value::as_str)
                == Some("idle")
        })
    }

    fn knows_thread(&self, thread_key: &ThreadKey) -> bool {
        self.threads
            .get(thread_key)
            .is_some_and(|thread| thread.record.is_some())
    }

    /// The `_zed/message_queue` a client gets when it Attaches.
    pub(crate) fn message_queue_notification(&self, thread_key: &ThreadKey) -> UntypedMessage {
        match self.message_queues.get(thread_key) {
            Some(queue) => queue.notification(&thread_key.session_id),
            None => MessageQueue::default().notification(&thread_key.session_id),
        }
    }

    /// Agent processes the Host has sent a queued message that they haven't
    /// answered yet.
    pub(crate) fn agents_sending_queued_messages(&self) -> impl Iterator<Item = u64> + '_ {
        self.message_queues
            .iter()
            .filter(|(_, queue)| queue.in_flight.is_some())
            .filter_map(|(thread_key, _)| {
                Some(self.threads.get(thread_key)?.session.as_ref()?.generation)
            })
    }
}

impl Host {
    /// Sends a client's message now if its Thread is idle, and otherwise
    /// queues it. Gives the request back for a Thread the Host doesn't know.
    pub(crate) fn send_or_queue_prompt(
        &self,
        client_id: ClientId,
        thread_key: ThreadKey,
        request: UntypedMessage,
        responder: Responder,
    ) -> Option<(UntypedMessage, Responder)> {
        let send_now = {
            let mut state = self.state();
            let state = &mut *state;
            if !state.knows_thread(&thread_key) {
                return Some((request, responder));
            }
            let idle = state.agent_idle(&thread_key);
            let queue = state.message_queues.entry(thread_key.clone()).or_default();
            // Sending a message is engaging with the Thread again, so it
            // resumes a paused queue.
            if idle && queue.in_flight.is_none() && (queue.paused || queue.messages.is_empty()) {
                queue.in_flight = Some(InFlight {
                    queued: None,
                    saw_work: false,
                });
                if queue.paused {
                    queue.paused = false;
                    self.message_queue_changed(state, &thread_key);
                }
                Some((request, responder))
            } else {
                let id = queue.push(request.params);
                queue.paused = false;
                self.message_queue_changed(state, &thread_key);
                respond(
                    responder,
                    Ok(json!({
                        "messageId": format!("_zed/queued/{id}"),
                        "_meta": {"zed": {"queuedMessageId": id}},
                    })),
                );
                None
            }
        };
        self.record_interaction(&thread_key);
        let Some((request, responder)) = send_now else {
            self.send_next_queued_message(&thread_key);
            return None;
        };

        let target = self
            .thread_session(&thread_key)
            .unwrap_or_else(|| Err(Error::internal_error()));
        match target {
            Ok(startup) => self.when_started(startup, move |host, agent| match agent {
                Ok(agent) => host.send_client_request(client_id, &agent, request, responder),
                Err(error) => {
                    host.prompt_answered(&thread_key, false);
                    respond(responder, Err(error));
                }
            }),
            Err(error) => {
                self.prompt_answered(&thread_key, false);
                respond(responder, Err(error));
            }
        }
        None
    }

    /// Notes the agent's answer to a message sent ahead of the queue: a
    /// client's, or the Host's own continue message.
    pub(crate) fn prompt_answered(&self, thread_key: &ThreadKey, accepted: bool) {
        let send_next = {
            let mut state = self.state();
            let idle = state.agent_idle(thread_key);
            let Some(in_flight) = state
                .message_queues
                .get_mut(thread_key)
                .and_then(|queue| queue.in_flight.take_if(|sent| sent.queued.is_none()))
            else {
                return;
            };
            accepted && in_flight.saw_work && idle
        };
        if send_next {
            self.send_next_queued_message(thread_key);
        }
    }

    /// Notes that the Host itself sends the Thread a message ahead of its
    /// queue, such as the continue message after a usage limit. Like a
    /// client's message it resumes the queue, whose messages go after it.
    /// Call [`Host::prompt_answered`] with the agent's answer.
    pub(crate) fn send_ahead_of_message_queue(&self, thread_key: &ThreadKey) {
        let mut state = self.state();
        let state = &mut *state;
        if !state.knows_thread(thread_key) {
            return;
        }
        let queue = state.message_queues.entry(thread_key.clone()).or_default();
        if queue.in_flight.is_none() {
            queue.in_flight = Some(InFlight {
                queued: None,
                saw_work: false,
            });
        }
        if queue.paused {
            queue.paused = false;
            self.message_queue_changed(state, thread_key);
        }
    }

    /// Sends the Thread's next queued message, if the Thread is idle and its
    /// queue isn't paused. Relaunches the agent if none runs the session.
    pub(crate) fn send_next_queued_message(&self, thread_key: &ThreadKey) {
        let prompt = {
            let mut state = self.state();
            let state = &mut *state;
            if !state.agent_idle(thread_key) {
                return;
            }
            let Some(queue) = state.message_queues.get_mut(thread_key) else {
                return;
            };
            if queue.paused || queue.in_flight.is_some() {
                return;
            }
            let Some(prompt) = queue.messages.pop_front() else {
                return;
            };
            queue.in_flight = Some(InFlight {
                queued: Some(prompt.clone()),
                saw_work: false,
            });
            self.message_queue_changed(state, thread_key);
            prompt
        };
        let target = self
            .thread_session(thread_key)
            .unwrap_or_else(|| Err(Error::internal_error()));
        let thread_key = thread_key.clone();
        match target {
            Ok(startup) => self.when_started(startup, move |host, agent| match agent {
                Ok(agent) => host.send_queued_prompt(thread_key, &agent, prompt.params),
                Err(error) => host.queued_prompt_answered(&thread_key, Err(error)),
            }),
            Err(error) => self.queued_prompt_answered(&thread_key, Err(error)),
        }
    }

    fn send_queued_prompt(&self, thread_key: ThreadKey, agent: &Arc<RunningAgent>, params: Value) {
        let response = agent
            .connection
            .send_request(UntypedMessage {
                method: "session/prompt".into(),
                params,
            })
            .block_task();
        let weak_host = Arc::downgrade(&self.0);
        self.0
            .executor
            .spawn(async move {
                let result = response.await;
                if let Some(host) = Host::upgrade(&weak_host) {
                    host.queued_prompt_answered(&thread_key, result);
                    host.refresh_idle_agents();
                }
            })
            .detach();
    }

    /// Notes the agent's answer to a queued message the Host sent. A message
    /// that failed goes back where it was, and the queue pauses.
    fn queued_prompt_answered(&self, thread_key: &ThreadKey, result: Result<Value, Error>) {
        let send_next = {
            let mut state = self.state();
            let state = &mut *state;
            let idle = state.agent_idle(thread_key);
            let Some(queue) = state.message_queues.get_mut(thread_key) else {
                return;
            };
            let Some(InFlight {
                queued: Some(prompt),
                saw_work,
            }) = queue.in_flight.take_if(|sent| sent.queued.is_some())
            else {
                return;
            };
            match result {
                Ok(_) => saw_work && idle,
                Err(error) => {
                    log::warn!(
                        "couldn't send a queued message to session {}: {error}",
                        thread_key.session_id
                    );
                    queue.put_back(prompt);
                    queue.paused = true;
                    self.message_queue_changed(state, thread_key);
                    false
                }
            }
        };
        if send_next {
            self.send_next_queued_message(thread_key);
        }
    }

    /// Follows the agent's state for the queue: when a turn ends, the next
    /// queued message goes out, unless the turn ended in a way that holds the
    /// queue back.
    pub(crate) fn message_queue_after_update(&self, thread_key: &ThreadKey, params: &Value) {
        let Some(update) = params
            .get("update")
            .filter(|update| update.get("sessionUpdate") == Some(&json!("state_update")))
        else {
            return;
        };
        let send_next = {
            let mut state = self.state();
            let state = &mut *state;
            if !state.knows_thread(thread_key) {
                return;
            }
            let queue = state.message_queues.entry(thread_key.clone()).or_default();
            if update.get("state").and_then(Value::as_str) != Some("idle") {
                queue.turn_in_progress = true;
                if let Some(in_flight) = &mut queue.in_flight {
                    in_flight.saw_work = true;
                }
                return;
            }
            let turn_ended = std::mem::take(&mut queue.turn_in_progress);
            if turn_ended && holds_back_queue(update) && !queue.paused {
                queue.paused = true;
                self.message_queue_changed(state, thread_key);
            }
            state
                .message_queues
                .get(thread_key)
                .is_some_and(|queue| queue.in_flight.is_none())
        };
        if send_next {
            self.send_next_queued_message(thread_key);
        }
    }

    /// Stop from any client pauses the Thread's queue for every client.
    pub(crate) fn pause_message_queue_on_stop(
        &self,
        client_id: ClientId,
        notification: &UntypedMessage,
    ) {
        if notification.method() != "session/cancel" {
            return;
        }
        let Some(session_id) = session_id(notification.params()) else {
            return;
        };
        let mut state = self.state();
        let state = &mut *state;
        let Some(agent_id) = state
            .clients
            .get(&client_id)
            .map(|client| client.agent_id.clone())
        else {
            return;
        };
        let thread_key = ThreadKey {
            agent_id,
            session_id,
        };
        if !state.knows_thread(&thread_key) {
            return;
        }
        let queue = state.message_queues.entry(thread_key.clone()).or_default();
        if !queue.paused {
            queue.paused = true;
            self.message_queue_changed(state, &thread_key);
        }
    }

    /// Resumes a Thread's paused queue, and sends its next message if the
    /// Thread is idle.
    pub(crate) fn resume_message_queue(&self, thread_key: &ThreadKey) -> Result<(), Error> {
        self.change_message_queue(thread_key, |queue| {
            let changed = queue.paused;
            queue.paused = false;
            Ok(changed)
        })?;
        self.send_next_queued_message(thread_key);
        Ok(())
    }

    /// Answers the Host's own requests about message queues. Gives the
    /// responder back for any other method.
    pub(crate) fn handle_message_queue_request(
        &self,
        agent_id: &crate::AgentId,
        request: &UntypedMessage,
        responder: Responder,
    ) -> Option<Responder> {
        let thread_key = |session_id: acp::SessionId| ThreadKey {
            agent_id: agent_id.clone(),
            session_id,
        };
        let result = match request.method() {
            EDIT_QUEUED_MESSAGE_METHOD => {
                parse::<EditQueuedMessageRequest>(request).and_then(|edit| {
                    if edit.content.is_empty() {
                        return Err(Error::invalid_params().data("the message is empty"));
                    }
                    let content = request.params()["content"].clone();
                    self.change_message_queue(&thread_key(edit.session_id), |queue| {
                        let message = queue.message_mut(edit.id)?;
                        let changed = message.params.get("prompt") != Some(&content);
                        if let Some(params) = message.params.as_object_mut() {
                            params.insert("prompt".into(), content);
                        }
                        Ok(changed)
                    })
                })
            }
            REMOVE_QUEUED_MESSAGE_METHOD => {
                parse::<RemoveQueuedMessageRequest>(request).and_then(|remove| {
                    self.change_message_queue(&thread_key(remove.session_id), |queue| {
                        let index = queue
                            .messages
                            .iter()
                            .position(|message| message.id == remove.id)
                            .ok_or_else(|| no_queued_message(remove.id))?;
                        queue.messages.remove(index);
                        Ok(true)
                    })
                })
            }
            RESUME_MESSAGE_QUEUE_METHOD => parse::<ResumeMessageQueueRequest>(request)
                .and_then(|resume| self.resume_message_queue(&thread_key(resume.session_id))),
            _ => return Some(responder),
        };
        respond(
            responder,
            result.and_then(|()| Ok(serde_json::to_value(MessageQueueResponse::default())?)),
        );
        None
    }

    /// Changes a known Thread's queue, saving it and sending it to every
    /// Attached client if `change` reports a change.
    fn change_message_queue(
        &self,
        thread_key: &ThreadKey,
        change: impl FnOnce(&mut MessageQueue) -> Result<bool, Error>,
    ) -> Result<(), Error> {
        let mut state = self.state();
        let state = &mut *state;
        if !state.knows_thread(thread_key) {
            return Err(Error::new(
                ErrorCode::RESOURCE_NOT_FOUND,
                format!("There's no Thread with session {}", thread_key.session_id),
            ));
        }
        let queue = state.message_queues.entry(thread_key.clone()).or_default();
        if change(queue)? {
            self.message_queue_changed(state, thread_key);
        }
        Ok(())
    }

    /// Saves a Thread's queue and sends it to every client Attached to the
    /// Thread. Called under the state lock, so clients get the changes in
    /// order.
    fn message_queue_changed(&self, state: &HostState, thread_key: &ThreadKey) {
        let Some(queue) = state.message_queues.get(thread_key) else {
            return;
        };
        self.0.records.save_message_queue(thread_key, queue);
        let notification = queue.notification(&thread_key.session_id);
        for connection in state.attached_clients(thread_key) {
            if let Err(error) = connection.send_notification(notification.clone()) {
                log::debug!("couldn't send a Thread's queue: {error}");
            }
        }
    }

    /// Restores the saved queues of the Host's Threads. Every Thread's queue
    /// starts paused, so that nothing a restarted Host does by itself sends a
    /// message.
    pub(crate) fn restore_message_queues(&self, queues: Vec<(ThreadKey, MessageQueue)>) {
        let mut state = self.state();
        let state = &mut *state;
        for (thread_key, queue) in queues {
            if state.knows_thread(&thread_key) {
                state.message_queues.insert(thread_key, queue);
            }
        }
        for thread_key in state.threads.keys() {
            state
                .message_queues
                .entry(thread_key.clone())
                .or_default()
                .paused = true;
        }
    }
}

fn parse<T: serde::de::DeserializeOwned>(request: &UntypedMessage) -> Result<T, Error> {
    serde_json::from_value(request.params().clone())
        .map_err(|error| Error::invalid_params().data(error.to_string()))
}

impl Records {
    pub(crate) fn save_message_queue(&self, thread_key: &ThreadKey, queue: &MessageQueue) {
        if self.database.is_none() {
            return;
        }
        let Some(messages) = serde_json::to_string(&queue.messages).log_err() else {
            return;
        };
        let row = (
            thread_key.agent_id.as_str().to_string(),
            thread_key.session_id.to_string(),
            queue.paused,
            queue.next_id,
            messages,
        );
        self.write("a Thread's message queue", move |connection| {
            connection.exec_bound(
                "INSERT INTO host_message_queues(agent_id, session_id, paused, next_id, messages)
                VALUES (?1, ?2, ?3, ?4, ?5)
                ON CONFLICT(agent_id, session_id) DO UPDATE SET
                    paused = excluded.paused,
                    next_id = excluded.next_id,
                    messages = excluded.messages",
            )?(row)
        });
    }

    pub(crate) fn load_message_queues(&self) -> Result<Vec<(ThreadKey, MessageQueue)>> {
        let Some(database) = &self.database else {
            return Ok(Vec::new());
        };
        database.select::<(String, String, bool, u64, String)>(
            "SELECT agent_id, session_id, paused, next_id, messages FROM host_message_queues",
        )?()?
        .into_iter()
        .map(|(agent_id, session_id, paused, next_id, messages)| {
            Ok((
                ThreadKey {
                    agent_id: crate::AgentId::from(agent_id.as_str()),
                    session_id: acp::SessionId::new(session_id),
                },
                MessageQueue {
                    messages: serde_json::from_str(&messages)?,
                    paused,
                    next_id,
                    ..MessageQueue::default()
                },
            ))
        })
        .collect()
    }
}
