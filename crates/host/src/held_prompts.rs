//! What the agent asks for waits on the Host until a screen answers it.
//!
//! Permission prompts and questions (session elicitations) are held until a
//! screen answers, and asked again on every screen that Attaches. The first
//! answer wins and is withdrawn from every other screen; a screen answering
//! "cancelled" only dismissed it there. Stop cancels them, and a prompt nobody
//! answers for [`PROMPT_EXPIRY`] is declined.
//!
//! A message that fails because the agent needs sign-in is kept and sent
//! again once a screen signs in.

use crate::{
    AgentId, ClientId, Host, HostInner, HostState, RunningAgent, ThreadKey, respond, session_id,
};
use agent_client_protocol::{
    Client, Error, ErrorCode, JsonRpcNotification, RequestCancellationHandle, UntypedMessage,
    v2::{self, Responder, schema as acp},
};
use futures::{
    channel::oneshot,
    future::{self, Either},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

/// How long a prompt waits for an answer before the Host declines it.
pub const PROMPT_EXPIRY: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// `_zed/signed_in`: the client finished an agent's sign-in the Host can't
/// see, such as a login command run in a terminal. Messages that failed
/// because the agent needed sign-in are sent again.
pub const SIGNED_IN_METHOD: &str = "_zed/signed_in";

const AUTH_REQUIRED: i32 = -32000;

/// `_zed/permission_withdrawn`: a permission request the Host sent this
/// client was answered elsewhere, or no longer needs an answer. The Host
/// also cancels the request itself with `$/cancel_request`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonRpcNotification)]
#[notification(method = "_zed/permission_withdrawn")]
#[serde(rename_all = "camelCase")]
pub struct PermissionWithdrawnNotification {
    pub session_id: acp::SessionId,
    pub tool_call_id: String,
    /// Matches `_meta.zed.requestId` of the withdrawn
    /// `session/request_permission`.
    pub request_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PromptKind {
    Permission,
    Elicitation,
}

impl PromptKind {
    /// Which of an agent's requests are held. An elicitation scoped to a
    /// client's request isn't: it goes to that client.
    pub(crate) fn of(request: &UntypedMessage) -> Option<Self> {
        match request.method() {
            "session/request_permission" => Some(Self::Permission),
            "elicitation/create" if request.params().get("sessionId").is_some() => {
                Some(Self::Elicitation)
            }
            _ => None,
        }
    }

    /// Whether a screen's answer only dismissed the prompt on that screen.
    fn is_dismissal(self, response: &Value) -> bool {
        match self {
            Self::Permission => {
                response.pointer("/outcome/outcome").and_then(Value::as_str) == Some("cancelled")
            }
            Self::Elicitation => response.get("action").and_then(Value::as_str) == Some("cancel"),
        }
    }

    fn cancelled(self) -> Value {
        match self {
            Self::Permission => json!({"outcome": {"outcome": "cancelled"}}),
            Self::Elicitation => json!({"action": "cancel"}),
        }
    }

    /// Rejects a permission with the request's own reject option, or
    /// declines a question.
    fn declined(self, request: &Value) -> Value {
        match self {
            Self::Permission => {
                let options = request
                    .get("options")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let reject = ["reject_once", "reject_always"]
                    .into_iter()
                    .find_map(|kind| {
                        options
                            .iter()
                            .find(|option| {
                                option.get("kind").and_then(Value::as_str) == Some(kind)
                            })?
                            .get("optionId")
                    });
                match reject {
                    Some(option_id) => {
                        json!({"outcome": {"outcome": "selected", "optionId": option_id}})
                    }
                    None => self.cancelled(),
                }
            }
            Self::Elicitation => json!({"action": "decline"}),
        }
    }
}

pub(crate) struct HeldPrompt {
    id: u64,
    kind: PromptKind,
    /// The agent's request, with `_meta.zed.requestId` added.
    request: UntypedMessage,
    agent_responder: Responder,
    asked: Vec<AskedClient>,
    /// Dropping this stops watching for the agent's cancellation and the
    /// expiry.
    _stop_watching: oneshot::Sender<()>,
}

struct AskedClient {
    ask_id: u64,
    client_id: ClientId,
    cancellation: RequestCancellationHandle,
}

enum PromptEnd {
    Answered(Value),
    Cancelled,
    Expired,
}

impl HeldPrompt {
    fn session_id(&self) -> Option<acp::SessionId> {
        session_id(self.request.params())
    }

    /// Cancels the prompt on a client that is still connected.
    pub(crate) fn withdraw_from(&mut self, client_id: ClientId) {
        for asked in self
            .asked
            .iter()
            .filter(|asked| asked.client_id == client_id)
        {
            if let Err(error) = asked.cancellation.cancel() {
                log::debug!("couldn't withdraw a prompt: {error}");
            }
        }
        self.forget(client_id);
    }

    /// Forgets a client that went away.
    pub(crate) fn forget(&mut self, client_id: ClientId) {
        self.asked.retain(|asked| asked.client_id != client_id);
    }

    fn withdrawal(&self) -> Option<PermissionWithdrawnNotification> {
        if self.kind != PromptKind::Permission {
            return None;
        }
        let params = self.request.params();
        let request_id = self.id.to_string();
        let tool_call_id = params
            .pointer("/subject/toolCall/toolCallId")
            .or_else(|| params.pointer("/subject/toolCallId"))
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("permission-{request_id}"));
        Some(PermissionWithdrawnNotification {
            session_id: self.session_id()?,
            tool_call_id,
            request_id,
        })
    }
}

impl HostState {
    /// Holds an agent's prompt on its root Thread and asks every client
    /// Attached to it.
    pub(crate) fn hold_prompt(
        &mut self,
        host: &Arc<HostInner>,
        thread_key: ThreadKey,
        kind: PromptKind,
        mut request: UntypedMessage,
        agent_responder: Responder,
    ) {
        let id = self.next_prompt_id;
        self.next_prompt_id += 1;
        set_request_id(&mut request.params, id);

        let (stop_watching, stopped) = oneshot::channel::<()>();
        let agent_cancellation = agent_responder.cancellation();
        let expiry = host.executor.timer(PROMPT_EXPIRY);
        host.executor
            .spawn({
                let weak_host = Arc::downgrade(host);
                let thread_key = thread_key.clone();
                async move {
                    let agent_cancelled =
                        Box::pin(async move { agent_cancellation.cancelled().await });
                    let end = match future::select(
                        future::select(agent_cancelled, Box::pin(expiry)),
                        stopped,
                    )
                    .await
                    {
                        Either::Left((Either::Left(_), _)) => PromptEnd::Cancelled,
                        Either::Left((Either::Right(_), _)) => PromptEnd::Expired,
                        Either::Right(_) => return,
                    };
                    if let Some(host) = Host::upgrade(&weak_host) {
                        let mut state = host.state();
                        state.end_prompt(&thread_key, id, end);
                        state.lifecycle_changed();
                    }
                }
            })
            .detach();

        let mut prompt = HeldPrompt {
            id,
            kind,
            request,
            agent_responder,
            asked: Vec::new(),
            _stop_watching: stop_watching,
        };
        let attached = self
            .threads
            .get(&thread_key)
            .into_iter()
            .flat_map(|thread| &thread.attached)
            .filter_map(|client_id| {
                Some((*client_id, self.clients.get(client_id)?.connection.clone()))
            })
            .collect::<Vec<_>>();
        for (client_id, connection) in attached {
            let ask_id = self.next_prompt_id;
            self.next_prompt_id += 1;
            ask(
                host,
                &thread_key,
                &mut prompt,
                ask_id,
                client_id,
                &connection,
            );
        }
        let before = self.thread_status(&thread_key);
        self.thread_mut(thread_key.clone()).prompts.push(prompt);
        self.send_status_if_changed(&thread_key, before);
    }

    /// Asks a client that just Attached every prompt the Thread holds,
    /// again if it was asked before.
    pub(crate) fn ask_held_prompts(
        &mut self,
        host: &Arc<HostInner>,
        thread_key: &ThreadKey,
        client_id: ClientId,
    ) {
        let Some(connection) = self
            .clients
            .get(&client_id)
            .map(|client| client.connection.clone())
        else {
            return;
        };
        let Some(thread) = self.threads.get_mut(thread_key) else {
            return;
        };
        for prompt in &mut thread.prompts {
            prompt.withdraw_from(client_id);
            let ask_id = self.next_prompt_id;
            self.next_prompt_id += 1;
            ask(host, thread_key, prompt, ask_id, client_id, &connection);
        }
    }

    fn client_answered(
        &mut self,
        thread_key: &ThreadKey,
        prompt_id: u64,
        ask_id: u64,
        result: Result<Value, Error>,
    ) {
        let Some(prompt) = self.threads.get_mut(thread_key).and_then(|thread| {
            thread
                .prompts
                .iter_mut()
                .find(|prompt| prompt.id == prompt_id)
        }) else {
            return;
        };
        // An answer to a withdrawn ask is ignored.
        let Some(index) = prompt.asked.iter().position(|asked| asked.ask_id == ask_id) else {
            return;
        };
        prompt.asked.remove(index);
        match result {
            Ok(response) if !prompt.kind.is_dismissal(&response) => {
                self.end_prompt(thread_key, prompt_id, PromptEnd::Answered(response));
            }
            Ok(_) => {}
            Err(error) => log::debug!("a client couldn't answer a prompt: {error}"),
        }
    }

    /// Answers the agent and withdraws the prompt from every screen still
    /// showing it.
    fn end_prompt(&mut self, thread_key: &ThreadKey, prompt_id: u64, end: PromptEnd) {
        let before = self.thread_status(thread_key);
        let Some(thread) = self.threads.get_mut(thread_key) else {
            return;
        };
        let Some(index) = thread
            .prompts
            .iter()
            .position(|prompt| prompt.id == prompt_id)
        else {
            return;
        };
        let prompt = thread.prompts.remove(index);
        let answer = match end {
            PromptEnd::Answered(response) => response,
            PromptEnd::Cancelled => prompt.kind.cancelled(),
            PromptEnd::Expired => prompt.kind.declined(prompt.request.params()),
        };
        let withdrawal = prompt.withdrawal();
        for asked in &prompt.asked {
            if let Some(withdrawal) = &withdrawal
                && let Some(client) = self.clients.get(&asked.client_id)
                && let Err(error) = client.connection.send_notification(withdrawal.clone())
            {
                log::debug!("couldn't withdraw a prompt: {error}");
            }
            if let Err(error) = asked.cancellation.cancel() {
                log::debug!("couldn't withdraw a prompt: {error}");
            }
        }
        respond(prompt.agent_responder, Ok(answer));
        self.send_status_if_changed(thread_key, before);
    }
}

fn ask(
    host: &Arc<HostInner>,
    thread_key: &ThreadKey,
    prompt: &mut HeldPrompt,
    ask_id: u64,
    client_id: ClientId,
    connection: &v2::ConnectionTo<Client>,
) {
    let prepared = connection.prepare_request(prompt.request.clone());
    let cancellation = prepared.cancellation_handle();
    let weak_host = Arc::downgrade(host);
    let thread_key = thread_key.clone();
    let prompt_id = prompt.id;
    let registered = prepared.on_receiving_result(async move |result| {
        if let Some(host) = Host::upgrade(&weak_host) {
            host.state()
                .client_answered(&thread_key, prompt_id, ask_id, result);
        }
        Ok(())
    });
    match registered {
        Ok(()) => prompt.asked.push(AskedClient {
            ask_id,
            client_id,
            cancellation,
        }),
        Err(error) => log::warn!("couldn't ask a client a held prompt: {error}"),
    }
}

/// Adds `_meta.zed.requestId`, which names the prompt in a withdrawal.
fn set_request_id(params: &mut Value, id: u64) {
    let Some(params) = params.as_object_mut() else {
        return;
    };
    let meta = params.entry("_meta").or_insert_with(|| json!({}));
    if !meta.is_object() {
        *meta = json!({});
    }
    let Some(meta) = meta.as_object_mut() else {
        return;
    };
    let zed = meta.entry("zed").or_insert_with(|| json!({}));
    if !zed.is_object() {
        *zed = json!({});
    }
    if let Some(zed) = zed.as_object_mut() {
        zed.insert("requestId".into(), json!(id.to_string()));
    }
}

/// Messages that failed because the agent needed sign-in, oldest first.
#[derive(Default)]
pub(crate) struct AwaitingSignIn {
    messages: Vec<Value>,
}

impl AwaitingSignIn {
    pub(crate) fn is_needed(&self) -> bool {
        !self.messages.is_empty()
    }
}

impl HostState {
    /// Answers a Thread's held prompts with cancelled, as ACP requires after
    /// a cancel: all of them, or only those of one of its subagents.
    pub(crate) fn cancel_held_prompts(
        &mut self,
        thread_key: &ThreadKey,
        only_session: Option<&acp::SessionId>,
    ) {
        let Some(thread) = self.threads.get(thread_key) else {
            return;
        };
        let prompt_ids = thread
            .prompts
            .iter()
            .filter(|prompt| {
                only_session.is_none_or(|only| prompt.session_id().as_ref() == Some(only))
            })
            .map(|prompt| prompt.id)
            .collect::<Vec<_>>();
        for prompt_id in prompt_ids {
            self.end_prompt(thread_key, prompt_id, PromptEnd::Cancelled);
        }
    }
}

impl Host {
    /// The Thread a client's `session/cancel` stops.
    pub(crate) fn stopped_thread(
        &self,
        client_id: ClientId,
        notification: &UntypedMessage,
    ) -> Option<ThreadKey> {
        if notification.method() != "session/cancel" {
            return None;
        }
        let session_id = session_id(notification.params())?;
        let agent_id = self.state().clients.get(&client_id)?.agent_id.clone();
        Some(ThreadKey {
            agent_id,
            session_id,
        })
    }

    /// Stop answers the stopped session's held prompts. Stopping a Thread
    /// also stops its subagents.
    pub(crate) fn cancel_held_prompts(&self, stopped: &ThreadKey) {
        let mut state = self.state();
        let root = state.root_of(stopped);
        let only_session = (root != *stopped).then(|| stopped.session_id.clone());
        state.cancel_held_prompts(&root, only_session.as_ref());
    }

    /// Keeps a message the agent refused because it needs sign-in.
    pub(crate) fn message_failed(&self, agent_id: &AgentId, prompt: Value, error: &Error) {
        if error.code != ErrorCode::from(AUTH_REQUIRED) {
            return;
        }
        let Some(session_id) = session_id(&prompt) else {
            return;
        };
        let mut state = self.state();
        let root = state.root_of(&ThreadKey {
            agent_id: agent_id.clone(),
            session_id,
        });
        let before = state.thread_status(&root);
        state.thread_mut(root.clone()).sign_in.messages.push(prompt);
        state.send_status_if_changed(&root, before);
    }

    /// Puts back messages taken to be sent that couldn't be, ahead of any
    /// kept since.
    pub(crate) fn keep_for_sign_in(&self, thread_key: &ThreadKey, mut messages: Vec<Value>) {
        let mut state = self.state();
        let before = state.thread_status(thread_key);
        let sign_in = &mut state.thread_mut(thread_key.clone()).sign_in;
        messages.append(&mut sign_in.messages);
        sign_in.messages = messages;
        state.send_status_if_changed(thread_key, before);
    }

    /// Takes the messages a Thread keeps for sign-in, with the Thread that
    /// keeps them.
    pub(crate) fn take_messages_kept_for_sign_in(
        &self,
        thread_key: &ThreadKey,
    ) -> Option<(ThreadKey, Vec<Value>)> {
        let mut state = self.state();
        let root = state.root_of(thread_key);
        let before = state.thread_status(&root);
        let thread = state.threads.get_mut(&root)?;
        if !thread.sign_in.is_needed() {
            return None;
        }
        let messages = std::mem::take(&mut thread.sign_in.messages);
        state.send_status_if_changed(&root, before);
        Some((root, messages))
    }

    /// Sends every message kept for sign-in to the signed-in agent,
    /// relaunching it for a Thread no process runs.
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
            let Some(target) = self.thread_session(&thread_key) else {
                continue;
            };
            let Some((thread_key, kept)) = self.take_messages_kept_for_sign_in(&thread_key) else {
                continue;
            };
            match target {
                Ok(startup) => self.when_started(startup, move |host, agent| match agent {
                    Ok(agent) => host.send_kept_messages(&agent, &thread_key, kept),
                    Err(error) => {
                        log::warn!("couldn't send messages kept for sign-in: {error}");
                        host.keep_for_sign_in(&thread_key, kept);
                    }
                }),
                Err(error) => {
                    log::warn!("couldn't send messages kept for sign-in: {error}");
                    self.keep_for_sign_in(&thread_key, kept);
                }
            }
        }
    }

    pub(crate) fn send_kept_messages(
        &self,
        agent: &Arc<RunningAgent>,
        thread_key: &ThreadKey,
        messages: Vec<Value>,
    ) {
        for prompt in messages {
            let weak_host = Arc::downgrade(&self.0);
            let agent_id = thread_key.agent_id.clone();
            let registered = agent
                .connection
                .prepare_request(UntypedMessage {
                    method: "session/prompt".into(),
                    params: prompt.clone(),
                })
                .on_receiving_result(async move |result| {
                    if let Err(error) = result {
                        log::warn!("a message kept for sign-in failed again: {error}");
                        if let Some(host) = Host::upgrade(&weak_host) {
                            host.message_failed(&agent_id, prompt, &error);
                        }
                    }
                    Ok(())
                });
            if let Err(error) = registered {
                log::warn!("couldn't send a message kept for sign-in: {error}");
            }
        }
    }
}
