//! Each Thread's message queue, kept on the Host so that it keeps draining
//! while nothing is Attached and every client sees and edits the same one.
//!
//! A message a client sends while its Thread is busy waits in the queue, and
//! the Host sends the next one when a turn ends. Stop pauses the queue for
//! every client, and the next message any client sends resumes it, as in the
//! Paired Devices API. The queue is saved with the Thread's record, and a
//! restarted Host restores every queue paused, so that it never sends a
//! message by itself after a crash.
//!
//! A message the agent refuses because it needs sign-in goes back to the
//! front of the queue, which pauses, and the Thread needs sign-in until a
//! client signs in, resumes the queue or sends another message.

use crate::{
    AgentGeneration, AgentId, ClientId, Host, HostState, HostThreadStatus, RunningAgent, ThreadKey,
    parse,
    records::{Records, Saved},
    respond, session_id,
};
use agent_client_protocol::{
    Error, ErrorCode, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, UntypedMessage,
    v2::{Responder, schema as acp},
};
use anyhow::Result;
use futures::FutureExt as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::VecDeque, sync::Arc};
use util::ResultExt as _;

pub const MESSAGE_QUEUE_METHOD: &str = "_zed/message_queue";
pub const EDIT_QUEUED_MESSAGE_METHOD: &str = "_zed/edit_queued_message";
pub const REMOVE_QUEUED_MESSAGE_METHOD: &str = "_zed/remove_queued_message";
pub const RESUME_MESSAGE_QUEUE_METHOD: &str = "_zed/resume_message_queue";

/// `_zed/signed_in`: the client finished an agent's sign-in the Host can't
/// see, such as a login command run in a terminal. The queues of the
/// agent's Threads that need sign-in resume.
pub const SIGNED_IN_METHOD: &str = "_zed/signed_in";

const AUTH_REQUIRED: i32 = -32000;

/// Whether a Thread's queue waits because the agent refused a message for
/// want of sign-in.
#[derive(Default)]
pub(crate) struct AwaitingSignIn {
    needed: bool,
}

impl AwaitingSignIn {
    pub(crate) fn is_needed(&self) -> bool {
        self.needed
    }
}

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
    /// Whether the agent accepted a message whose turn it hasn't reported
    /// yet. The Thread counts as busy until the agent next reports idle.
    turn_accepted: bool,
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

/// Whether a turn ended because the agent needs sign-in, as claude-agent-acp
/// reports an expired login: the prompt was accepted, and the turn ends with
/// the error the agent would otherwise answer the prompt with.
fn needs_sign_in(idle_update: &Value) -> bool {
    idle_update.get("stopReason").and_then(Value::as_str) == Some("error")
        && idle_update.pointer("/error/code").and_then(Value::as_i64)
            == Some(i64::from(AUTH_REQUIRED))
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

    fn start_needing_sign_in(&mut self, thread_key: &ThreadKey) {
        self.set_needs_sign_in(thread_key, true);
    }

    /// Returns whether the Thread needed sign-in.
    fn stop_needing_sign_in(&mut self, thread_key: &ThreadKey) -> bool {
        self.set_needs_sign_in(thread_key, false)
    }

    /// Returns whether the Thread needed sign-in before. The caller saves
    /// the queue, which keeps the flag.
    fn set_needs_sign_in(&mut self, thread_key: &ThreadKey, needed: bool) -> bool {
        let before = self.thread_status(thread_key);
        let Some(thread) = self.threads.get_mut(thread_key) else {
            return false;
        };
        let was_needed = std::mem::replace(&mut thread.sign_in.needed, needed);
        if was_needed != needed {
            self.send_status_if_changed(thread_key, before);
        }
        was_needed
    }

    /// The `_zed/message_queue` a client gets when it Attaches.
    pub(crate) fn message_queue_notification(&self, thread_key: &ThreadKey) -> UntypedMessage {
        match self.message_queues.get(thread_key) {
            Some(queue) => queue.notification(&thread_key.session_id),
            None => MessageQueue::default().notification(&thread_key.session_id),
        }
    }

    /// Whether a message's turn is starting: the message is on its way to
    /// the agent, or the agent accepted it and hasn't reported idle since.
    /// Either way the Thread doesn't show as running yet.
    pub(crate) fn starting_turns(&self) -> bool {
        self.message_queues.iter().any(|(thread_key, queue)| {
            queue.in_flight.is_some()
                || queue.turn_accepted
                    && self
                        .threads
                        .get(thread_key)
                        .is_some_and(|thread| thread.session.is_some())
        })
    }

    /// Agent processes the Host has sent a queued message that they haven't
    /// answered yet.
    pub(crate) fn agents_sending_queued_messages(
        &self,
    ) -> impl Iterator<Item = AgentGeneration> + '_ {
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
            // The message the agent refused for want of sign-in goes first:
            // a new message tells that a sign-in the Host can't see is done.
            let signed_in = state.stop_needing_sign_in(&thread_key);
            let queue = state.message_queues.entry(thread_key.clone()).or_default();
            // Sending a message is engaging with the Thread again, so it
            // resumes a paused queue.
            if idle
                && !signed_in
                && queue.in_flight.is_none()
                && (queue.paused || queue.messages.is_empty())
            {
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
            let Some(queue) = state.message_queues.get_mut(thread_key) else {
                return;
            };
            let Some(in_flight) = queue.in_flight.take_if(|sent| sent.queued.is_none()) else {
                return;
            };
            if accepted && !in_flight.saw_work {
                queue.turn_accepted = true;
            }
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
        self.send_in_flight_prompt(thread_key, prompt);
    }

    /// Sends a message the Host sends for a client that doesn't wait for the
    /// agent's answer, such as a Watch wake-up: right away if the Thread is
    /// stopped and nothing else is on its way, and otherwise at the end of
    /// the queue. Unlike a client's message it never resumes a paused queue
    /// or retries a sign-in, so a queue someone paused stays paused with it.
    /// Returns whether it went right away.
    pub(crate) fn send_or_queue_host_message(
        &self,
        thread_key: &ThreadKey,
        params: Value,
    ) -> Result<bool, Error> {
        let prompt = {
            let mut state = self.state();
            let state = &mut *state;
            let Some(status) = state
                .thread_status(thread_key)
                .filter(|_| state.knows_thread(thread_key))
            else {
                return Err(Error::new(
                    ErrorCode::RESOURCE_NOT_FOUND,
                    format!("There's no Thread with session {}", thread_key.session_id),
                ));
            };
            // A Thread waiting for a person, a sign-in or a usage reset isn't
            // stopped, so the message waits for it in the queue.
            let stopped =
                status.status == HostThreadStatus::Stopped && state.agent_idle(thread_key);
            let queue = state.message_queues.entry(thread_key.clone()).or_default();
            if !stopped
                || queue.in_flight.is_some()
                || (!queue.paused && !queue.messages.is_empty())
            {
                queue.push(params);
                self.message_queue_changed(state, thread_key);
                return Ok(false);
            }
            let prompt = QueuedPrompt {
                id: queue.next_id,
                params,
            };
            queue.next_id += 1;
            queue.in_flight = Some(InFlight {
                queued: Some(prompt.clone()),
                saw_work: false,
            });
            prompt
        };
        self.send_in_flight_prompt(thread_key, prompt);
        Ok(true)
    }

    /// Sends the message marked in flight in the Thread's queue, relaunching
    /// the agent if none runs the session. If that fails, the message goes
    /// back to the queue, which pauses.
    fn send_in_flight_prompt(&self, thread_key: &ThreadKey, prompt: QueuedPrompt) {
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
        self.thread_sent_message(&thread_key);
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
                Ok(_) => {
                    if !saw_work {
                        queue.turn_accepted = true;
                    }
                    // The accepted message is no longer saved as on its way.
                    drop(self.save_message_queue(state, thread_key));
                    saw_work && idle
                }
                Err(error) => {
                    log::warn!(
                        "couldn't send a queued message to session {}: {error}",
                        thread_key.session_id
                    );
                    queue.put_back(prompt);
                    queue.paused = true;
                    if error.code == ErrorCode::from(AUTH_REQUIRED) {
                        state.start_needing_sign_in(thread_key);
                    }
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
            queue.turn_accepted = false;
            let turn_ended = std::mem::take(&mut queue.turn_in_progress);
            if turn_ended && holds_back_queue(update) && !queue.paused {
                queue.paused = true;
                self.message_queue_changed(state, thread_key);
            }
            // The agent kept the message in its session (it sent the
            // message's `user_message`), so unlike a refused prompt it isn't
            // queued again: sending it after sign-in would repeat it.
            if turn_ended && needs_sign_in(update) {
                state.start_needing_sign_in(thread_key);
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

    /// Pauses the queue of a Thread whose agent process ended mid-turn. The
    /// Host doesn't restart a crashed agent, so it must not relaunch one to
    /// send the next queued message by itself either.
    pub(crate) fn pause_message_queue_after_agent_exit(&self, thread_key: &ThreadKey) {
        let mut state = self.state();
        let state = &mut *state;
        if !state.knows_thread(thread_key) {
            return;
        }
        let queue = state.message_queues.entry(thread_key.clone()).or_default();
        queue.turn_in_progress = false;
        if !queue.paused {
            queue.paused = true;
            self.message_queue_changed(state, thread_key);
        }
    }

    /// Resumes a Thread's paused queue, and sends its next message if the
    /// Thread is idle.
    pub(crate) fn resume_message_queue(&self, thread_key: &ThreadKey) -> Result<(), Error> {
        let signed_in = self.state().stop_needing_sign_in(thread_key);
        // Resuming answers right away: the queue starts sending either way.
        drop(self.change_message_queue(thread_key, |queue| {
            let changed = queue.paused || signed_in;
            queue.paused = false;
            Ok(changed)
        })?);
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
        let saved = match request.method() {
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
                .and_then(|resume| self.resume_message_queue(&thread_key(resume.session_id)))
                .map(|()| None),
            _ => return Some(responder),
        };
        let saved = match saved {
            Ok(saved) => saved,
            Err(error) => {
                respond(responder, Err(error));
                return None;
            }
        };
        // An edit is answered once it's saved. Clients Attached to the Thread
        // already got the queue, in order with its other changes.
        self.0
            .executor
            .spawn(async move {
                let result = match saved {
                    Some(saved) => saved.await.map_err(|error| {
                        Error::internal_error().data(format!("couldn't save the change: {error:#}"))
                    }),
                    None => Ok(()),
                };
                respond(
                    responder,
                    result
                        .and_then(|()| Ok(serde_json::to_value(MessageQueueResponse::default())?)),
                );
            })
            .detach();
        None
    }

    /// Changes a known Thread's queue, saving it and sending it to every
    /// Attached client if `change` reports a change. Returns the save, if
    /// there was one.
    fn change_message_queue(
        &self,
        thread_key: &ThreadKey,
        change: impl FnOnce(&mut MessageQueue) -> Result<bool, Error>,
    ) -> Result<Option<Saved>, Error> {
        let mut state = self.state();
        let state = &mut *state;
        if !state.knows_thread(thread_key) {
            return Err(Error::new(
                ErrorCode::RESOURCE_NOT_FOUND,
                format!("There's no Thread with session {}", thread_key.session_id),
            ));
        }
        let queue = state.message_queues.entry(thread_key.clone()).or_default();
        if !change(queue)? {
            return Ok(None);
        }
        let saved = self.save_message_queue(state, thread_key);
        self.send_message_queue(state, thread_key);
        Ok(Some(saved))
    }

    fn save_message_queue(&self, state: &HostState, thread_key: &ThreadKey) -> Saved {
        let Some(queue) = state.message_queues.get(thread_key) else {
            return futures::future::ready(Ok(())).boxed();
        };
        let needs_sign_in = state
            .threads
            .get(thread_key)
            .is_some_and(|thread| thread.sign_in.is_needed());
        self.0
            .records
            .save_message_queue(thread_key, queue, needs_sign_in)
    }

    /// Saves a Thread's queue and sends it to every client Attached to the
    /// Thread. Called under the state lock, so clients get the changes in
    /// order.
    fn message_queue_changed(&self, state: &HostState, thread_key: &ThreadKey) {
        // The write is queued already, so dropping it only drops its result.
        drop(self.save_message_queue(state, thread_key));
        self.send_message_queue(state, thread_key);
    }

    fn send_message_queue(&self, state: &HostState, thread_key: &ThreadKey) {
        let Some(queue) = state.message_queues.get(thread_key) else {
            return;
        };
        let notification = queue.notification(&thread_key.session_id);
        for connection in state.attached_clients(thread_key) {
            if let Err(error) = connection.send_notification(notification.clone()) {
                log::debug!("couldn't send a Thread's queue: {error}");
            }
        }
    }

    /// Puts a client's message the agent refused for want of sign-in at the
    /// front of its Thread's queue, and pauses the queue until a client signs
    /// in.
    pub(crate) fn message_failed(&self, agent_id: &AgentId, prompt: Value, error: &Error) {
        if error.code != ErrorCode::from(AUTH_REQUIRED) {
            return;
        }
        let Some(session_id) = session_id(&prompt) else {
            return;
        };
        let mut state = self.state();
        let state = &mut *state;
        let thread_key = state.root_of(&ThreadKey {
            agent_id: agent_id.clone(),
            session_id,
        });
        if !state.knows_thread(&thread_key) {
            return;
        }
        let queue = state.message_queues.entry(thread_key.clone()).or_default();
        let id = queue.next_id;
        queue.next_id += 1;
        queue
            .messages
            .push_front(QueuedPrompt { id, params: prompt });
        queue.paused = true;
        state.start_needing_sign_in(&thread_key);
        self.message_queue_changed(state, &thread_key);
    }

    /// Resumes the queue of each of the agent's Threads that needs sign-in.
    pub(crate) fn signed_in(&self, agent_id: &AgentId) {
        let waiting = self
            .state()
            .threads
            .iter()
            .filter(|(thread_key, thread)| {
                &thread_key.agent_id == agent_id && thread.sign_in.is_needed()
            })
            .map(|(thread_key, _)| thread_key.clone())
            .collect::<Vec<_>>();
        for thread_key in waiting {
            self.resume_message_queue(&thread_key).log_err();
        }
    }

    /// Restores the saved queues of the Host's Threads. Every Thread's queue
    /// starts paused, so that nothing a restarted Host does by itself sends a
    /// message.
    pub(crate) fn restore_message_queues(&self, queues: Vec<(ThreadKey, MessageQueue, bool)>) {
        let mut state = self.state();
        let state = &mut *state;
        for (thread_key, queue, needs_sign_in) in queues {
            let Some(thread) = state
                .threads
                .get_mut(&thread_key)
                .filter(|thread| thread.record.is_some())
            else {
                continue;
            };
            thread.sign_in.needed = needs_sign_in;
            state.message_queues.insert(thread_key, queue);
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

impl Records {
    pub(crate) fn save_message_queue(
        &self,
        thread_key: &ThreadKey,
        queue: &MessageQueue,
        needs_sign_in: bool,
    ) -> Saved {
        if self.database.is_none() {
            return futures::future::ready(Ok(())).boxed();
        }
        // A message on its way to the agent stays saved until the agent
        // accepts it, so a crash meanwhile doesn't lose it.
        let on_its_way = queue
            .in_flight
            .as_ref()
            .and_then(|in_flight| in_flight.queued.as_ref());
        let messages = on_its_way
            .into_iter()
            .chain(&queue.messages)
            .collect::<Vec<_>>();
        let messages = match serde_json::to_string(&messages) {
            Ok(messages) => messages,
            Err(error) => return futures::future::ready(Err(error.into())).boxed(),
        };
        let row = (
            thread_key.agent_id.as_str().to_string(),
            thread_key.session_id.to_string(),
            queue.paused,
            queue.next_id,
            messages,
            needs_sign_in,
        );
        self.write_and_confirm("a Thread's message queue", move |connection| {
            connection.exec_bound(
                "INSERT INTO host_message_queues(agent_id, session_id, paused, next_id, messages,
                    needs_sign_in)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                ON CONFLICT(agent_id, session_id) DO UPDATE SET
                    paused = excluded.paused,
                    next_id = excluded.next_id,
                    messages = excluded.messages,
                    needs_sign_in = excluded.needs_sign_in",
            )?(row)
        })
    }

    /// Each saved queue, with whether its Thread needs sign-in.
    pub(crate) fn load_message_queues(&self) -> Result<Vec<(ThreadKey, MessageQueue, bool)>> {
        let Some(database) = &self.database else {
            return Ok(Vec::new());
        };
        database.select::<(String, String, bool, u64, String, bool)>(
            "SELECT agent_id, session_id, paused, next_id, messages, needs_sign_in
            FROM host_message_queues",
        )?()?
        .into_iter()
        .map(
            |(agent_id, session_id, paused, next_id, messages, needs_sign_in)| {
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
                    needs_sign_in,
                ))
            },
        )
        .collect()
    }
}
