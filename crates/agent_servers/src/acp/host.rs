//! Zed's side of a Host connection (ADR 0012). In a remote project, an agent
//! that speaks ACP v2 runs in the remote's Host, and Zed Attaches to its
//! Threads through `remote_server attach` instead of launching the agent.
//! Dropping the connection only Detaches: the Threads keep running.

use super::{ForegroundWork, enqueue_notification, session_thread};
use acp_thread::{AcpThread, RemoteQueueChange, RemoteQueueId};
use agent_client_protocol::{Client, DynConnectTo, UntypedMessage, v2::schema as acp};
use anyhow::{Context as _, Result, anyhow};
use collections::HashMap;
use futures::{FutureExt as _, channel::mpsc, future::LocalBoxFuture};
use gpui::{App, AsyncApp, Context, Entity, EventEmitter, Global, Task};
use host::{
    EDIT_QUEUED_MESSAGE_METHOD, LAST_TURNS_REPLAY_CURSOR, LINK_PULL_REQUEST_METHOD,
    LinkPullRequestRequest, REMOVE_QUEUED_MESSAGE_METHOD, RESTART_WHEN_IDLE_METHOD,
    SET_WAKE_ON_FAILED_CHECKS_METHOD, SET_WATCH_METHOD, SIGNED_IN_METHOD,
    SetWakeOnFailedChecksRequest, SetWatchRequest, SetWatchResponse, THREAD_GITHUB_METHOD,
    TURN_REPLAY_CURSOR, ThreadGitHub, ThreadGitHubRequest, ThreadRecordNotification,
    UNLINK_PULL_REQUEST_METHOD, UnlinkPullRequestRequest, WATCH_WAKE_UP_METHOD, WatchWakeUpRequest,
    WatchWakeUpResponse, zed_meta,
};
use project::{AgentId, Project};
use remote::CommandTemplate;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{cell::RefCell, rc::Rc};

pub use host::{
    HostNotice, HostThreadStatus, MessageQueueNotification, QueuedMessage, ThreadStatusNotification,
};

/// How many turns opening a Thread replays, and how many each earlier page
/// adds.
pub const PAGE_TURNS: usize = 20;

type ConnectToHost = dyn Fn(&Entity<Project>, &mut App) -> Option<Result<DynConnectTo<Client>>>;

/// Replaces how Zed reaches a project's Host. Tests put an in-process Host
/// here. Without it, a remote project's Host is reached through
/// `remote_server attach` over the project's own transport.
#[derive(Clone)]
pub struct HostConnector(Rc<ConnectToHost>);

impl Global for HostConnector {}

impl HostConnector {
    /// `connect` returns `None` for a project that has no Host, so that its
    /// agents are launched directly.
    pub fn set_global(
        connect: impl Fn(&Entity<Project>, &mut App) -> Option<Result<DynConnectTo<Client>>> + 'static,
        cx: &mut App,
    ) {
        cx.set_global(Self(Rc::new(connect)));
    }
}

pub(crate) enum HostTarget {
    Process(CommandTemplate),
    InMemory(DynConnectTo<Client>),
}

/// How to reach the project's Host, or `None` when its agents should be
/// launched directly: local projects, and remotes that can't run a Host.
pub(crate) fn host_target(project: &Entity<Project>, cx: &mut App) -> Option<Result<HostTarget>> {
    if let Some(connector) = cx.try_global::<HostConnector>().cloned() {
        return (connector.0)(project, cx).map(|transport| transport.map(HostTarget::InMemory));
    }
    let remote_client = project.read(cx).remote_client()?;
    match remote_client.read(cx).build_host_attach_command() {
        Ok(template) => Some(Ok(HostTarget::Process(template))),
        Err(error) => {
            log::info!("launching agents directly, without a Host: {error:#}");
            None
        }
    }
}

/// Which turns a Thread's replay covered, from the resume response's
/// `_meta.zed.replay`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplayPage {
    pub from_turn: usize,
    pub turn_count: usize,
}

impl ReplayPage {
    pub(crate) fn from_resume_meta(meta: Option<&acp::Meta>) -> Option<Self> {
        let replay = zed_meta::field(meta, zed_meta::REPLAY)?;
        match serde_json::from_value(replay.clone()) {
            Ok(page) => Some(page),
            Err(error) => {
                log::warn!("ignoring a Host replay description Zed can't read: {error}");
                None
            }
        }
    }

    /// The first turn of the page before this one, if the replay didn't
    /// start at the first turn.
    pub fn previous_page_start(&self) -> Option<usize> {
        (self.from_turn > 0).then(|| self.from_turn.saturating_sub(PAGE_TURNS))
    }
}

pub(crate) type HostRequester =
    Rc<dyn Fn(UntypedMessage) -> LocalBoxFuture<'static, Result<Value>>>;

/// What the Host told this connection about its Threads and itself.
pub struct HostConnectionState {
    agent_id: AgentId,
    threads: HashMap<acp::SessionId, HostThread>,
    notices: Vec<HostNotice>,
    /// Sends the Host a request, once the connection is up.
    requester: Option<HostRequester>,
}

#[derive(Default)]
pub struct HostThread {
    pub status: Option<ThreadStatusNotification>,
    pub queue: Option<MessageQueueNotification>,
    pub replay: Option<ReplayPage>,
    /// The Thread Branch, Linked Pull Requests and Watches the Host keeps.
    pub github: Option<ThreadGitHub>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum HostConnectionEvent {
    /// The connection is up, so requests can go to the Host.
    Connected,
    ThreadStatusChanged(acp::SessionId),
    MessageQueueChanged(acp::SessionId),
    ThreadGitHubChanged(acp::SessionId),
    Notice(HostNotice),
}

impl EventEmitter<HostConnectionEvent> for HostConnectionState {}

impl HostConnectionState {
    pub(crate) fn new(agent_id: AgentId) -> Self {
        Self {
            agent_id,
            threads: HashMap::default(),
            notices: Vec::new(),
            requester: None,
        }
    }

    pub(crate) fn set_requester(&mut self, requester: HostRequester, cx: &mut Context<Self>) {
        self.requester = Some(requester);
        cx.emit(HostConnectionEvent::Connected);
    }

    pub fn is_connected(&self) -> bool {
        self.requester.is_some()
    }

    /// The Thread's GitHub fields, once the Host reported them.
    pub fn github(&self, session_id: &acp::SessionId) -> Option<&ThreadGitHub> {
        self.threads.get(session_id)?.github.as_ref()
    }

    /// Reads the Thread's GitHub fields from the Host. Fails for a session
    /// the Host has no record of.
    pub fn read_github(
        &mut self,
        session_id: acp::SessionId,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let request = ThreadGitHubRequest {
            session_id: session_id.clone(),
        };
        self.update_github(
            session_id,
            THREAD_GITHUB_METHOD,
            &request,
            github_answer,
            cx,
        )
    }

    pub fn link_pull_request(
        &mut self,
        request: LinkPullRequestRequest,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let session_id = request.session_id.clone();
        self.update_github(
            session_id,
            LINK_PULL_REQUEST_METHOD,
            &request,
            github_answer,
            cx,
        )
    }

    pub fn unlink_pull_request(
        &mut self,
        request: UnlinkPullRequestRequest,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let session_id = request.session_id.clone();
        self.update_github(
            session_id,
            UNLINK_PULL_REQUEST_METHOD,
            &request,
            github_answer,
            cx,
        )
    }

    pub fn set_watch(
        &mut self,
        request: SetWatchRequest,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let session_id = request.session_id.clone();
        self.update_github(session_id, SET_WATCH_METHOD, &request, set_watch_answer, cx)
    }

    pub fn set_wake_on_failed_checks(
        &mut self,
        request: SetWakeOnFailedChecksRequest,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let session_id = request.session_id.clone();
        self.update_github(
            session_id,
            SET_WAKE_ON_FAILED_CHECKS_METHOD,
            &request,
            github_answer,
            cx,
        )
    }

    /// Asks the Host to wake the Thread that watches a pull request about new
    /// GitHub events. The Host answers which of them it already handled.
    pub fn wake_up(
        &self,
        request: WatchWakeUpRequest,
        cx: &mut Context<Self>,
    ) -> Task<Result<WatchWakeUpResponse>> {
        let response = self.request(WATCH_WAKE_UP_METHOD, &request);
        cx.spawn(async move |_, _| Ok(serde_json::from_value(response.await?)?))
    }

    /// Tells the Host that a sign-in it couldn't see finished, such as one in
    /// a terminal, so the queues of the agent's Threads that need sign-in
    /// resume.
    pub fn send_signed_in(&self, cx: &App) -> Task<Result<()>> {
        let response = self.request(SIGNED_IN_METHOD, &serde_json::json!({}));
        cx.foreground_executor()
            .spawn(async move { response.await.map(|_| ()) })
    }

    /// Asks the Host to exit as soon as no Thread is running or waiting.
    /// Zed then Attaches again through `remote_server attach`, which starts
    /// the newest version installed.
    pub fn restart_when_idle(&self, cx: &App) -> Task<Result<()>> {
        let response = self.request(RESTART_WHEN_IDLE_METHOD, &serde_json::json!({}));
        cx.foreground_executor()
            .spawn(async move { response.await.map(|_| ()) })
    }

    /// Changes the Thread's queue, which the Host keeps. A message added
    /// while its Thread is busy waits in that queue.
    pub(crate) fn change_message_queue(
        &self,
        session_id: &acp::SessionId,
        change: RemoteQueueChange,
        cx: &App,
    ) -> Task<Result<()>> {
        let response = match change {
            RemoteQueueChange::Add { content, .. } => self.request(
                acp::AGENT_METHOD_NAMES.session_prompt,
                &acp::PromptRequest::new(session_id.clone(), content),
            ),
            RemoteQueueChange::Edit { id, content } => self.request(
                EDIT_QUEUED_MESSAGE_METHOD,
                &serde_json::json!({ "sessionId": session_id, "id": id.0, "content": content }),
            ),
            RemoteQueueChange::Remove { id } => self.request(
                REMOVE_QUEUED_MESSAGE_METHOD,
                &serde_json::json!({ "sessionId": session_id, "id": id.0 }),
            ),
        };
        cx.foreground_executor()
            .spawn(async move { response.await.map(|_| ()) })
    }

    fn request(
        &self,
        method: &'static str,
        params: &impl Serialize,
    ) -> LocalBoxFuture<'static, Result<Value>> {
        let Some(requester) = self.requester.clone() else {
            return async { Err(anyhow!("Zed isn't connected to the Host yet")) }.boxed_local();
        };
        match serde_json::to_value(params) {
            Ok(params) => requester(UntypedMessage {
                method: method.into(),
                params,
            }),
            Err(error) => async move { Err(error.into()) }.boxed_local(),
        }
    }

    /// Sends a request whose answer holds the Thread's GitHub fields, which
    /// `github_in` takes out of it, and keeps them.
    fn update_github(
        &mut self,
        session_id: acp::SessionId,
        method: &'static str,
        params: &impl Serialize,
        github_in: fn(Value) -> Result<ThreadGitHub>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let response = self.request(method, params);
        cx.spawn(async move |this, cx| {
            let github = github_in(response.await?)
                .with_context(|| format!("The Host's answer to {method} has no GitHub fields"))?;
            this.update(cx, |this, cx| this.set_github(session_id, github, cx))
        })
    }

    fn set_github(
        &mut self,
        session_id: acp::SessionId,
        github: ThreadGitHub,
        cx: &mut Context<Self>,
    ) {
        let thread = self.threads.entry(session_id.clone()).or_default();
        if thread.github.as_ref() != Some(&github) {
            thread.github = Some(github);
            cx.emit(HostConnectionEvent::ThreadGitHubChanged(session_id));
        }
    }

    pub fn agent_id(&self) -> &AgentId {
        &self.agent_id
    }

    pub fn thread(&self, session_id: &acp::SessionId) -> Option<&HostThread> {
        self.threads.get(session_id)
    }

    pub fn status(&self, session_id: &acp::SessionId) -> Option<HostThreadStatus> {
        Some(self.threads.get(session_id)?.status.as_ref()?.status)
    }

    pub fn notices(&self) -> &[HostNotice] {
        &self.notices
    }

    pub(crate) fn set_replay(&mut self, session_id: acp::SessionId, replay: Option<ReplayPage>) {
        self.threads.entry(session_id).or_default().replay = replay;
    }
}

/// The answer of most GitHub requests: the Thread's GitHub fields.
fn github_answer(answer: Value) -> Result<ThreadGitHub> {
    Ok(serde_json::from_value(answer)?)
}

fn set_watch_answer(answer: Value) -> Result<ThreadGitHub> {
    Ok(serde_json::from_value::<SetWatchResponse>(answer)?.github)
}

/// A v2 connection's link to the Host its agent runs in.
pub(crate) struct HostAttachment {
    state: Entity<HostConnectionState>,
    /// Zed's Thread ids for the next new session and for sessions about to
    /// be resumed, sent to the Host so its record keeps them.
    thread_ids: RefCell<ZedThreadIds>,
}

#[derive(Default)]
struct ZedThreadIds {
    next_new_session: Option<String>,
    resumed_sessions: HashMap<acp::SessionId, String>,
}

impl HostAttachment {
    pub(crate) fn new(state: Entity<HostConnectionState>) -> Self {
        Self {
            state,
            thread_ids: RefCell::default(),
        }
    }

    pub(crate) fn state(&self) -> &Entity<HostConnectionState> {
        &self.state
    }

    /// The Host serves several agents: this names the one to Attach to.
    pub(crate) fn initialize_meta(agent_id: &AgentId) -> acp::Meta {
        zed_meta::meta(zed_meta::AGENT, agent_id.0.as_ref())
    }

    pub(crate) fn name_new_session(&self, thread_id: String) {
        self.thread_ids.borrow_mut().next_new_session = Some(thread_id);
    }

    pub(crate) fn name_resumed_session(&self, session_id: &acp::SessionId, thread_id: String) {
        self.thread_ids
            .borrow_mut()
            .resumed_sessions
            .insert(session_id.clone(), thread_id);
    }

    /// The `_meta` of the next `session/new`, naming its Zed Thread.
    pub(crate) fn new_session_meta(&self) -> Option<acp::Meta> {
        let thread_id = self.thread_ids.borrow_mut().next_new_session.take()?;
        Some(zed_meta::meta(zed_meta::THREAD_ID, thread_id))
    }

    /// The `_meta` of a `session/resume`, naming its Zed Thread.
    pub(crate) fn resume_meta(&self, session_id: &acp::SessionId) -> Option<acp::Meta> {
        let thread_id = self
            .thread_ids
            .borrow_mut()
            .resumed_sessions
            .remove(session_id)?;
        Some(zed_meta::meta(zed_meta::THREAD_ID, thread_id))
    }
}

/// The Host's cursor replaying a Thread's newest page of turns.
pub(crate) fn last_turns_cursor() -> Result<acp::ReplayFrom> {
    Ok(serde_json::from_value(
        serde_json::json!({ "type": LAST_TURNS_REPLAY_CURSOR, "count": PAGE_TURNS }),
    )?)
}

/// The Host's cursor replaying a Thread from turn `turn` on.
pub(crate) fn turn_cursor(turn: usize) -> Result<acp::ReplayFrom> {
    Ok(serde_json::from_value(
        serde_json::json!({ "type": TURN_REPLAY_CURSOR, "turn": turn }),
    )?)
}

pub(crate) fn dispatch_thread_status(
    dispatch_tx: &mpsc::UnboundedSender<ForegroundWork>,
    state: Option<&Entity<HostConnectionState>>,
    notification: ThreadStatusNotification,
) {
    let Some(state) = state else {
        return;
    };
    enqueue_notification(
        dispatch_tx,
        (state.clone(), notification),
        |(state, notification), cx: &mut AsyncApp, _| {
            state.update(cx, |state, cx| {
                let session_id = notification.session_id.clone();
                state.threads.entry(session_id.clone()).or_default().status = Some(notification);
                cx.emit(HostConnectionEvent::ThreadStatusChanged(session_id));
            });
        },
    );
}

pub(crate) fn dispatch_message_queue(
    dispatch_tx: &mpsc::UnboundedSender<ForegroundWork>,
    state: Option<&Entity<HostConnectionState>>,
    notification: MessageQueueNotification,
) {
    let Some(state) = state else {
        return;
    };
    enqueue_notification(
        dispatch_tx,
        (state.clone(), notification),
        |(state, notification), cx: &mut AsyncApp, context| {
            let session_id = notification.session_id.clone();
            state.update(cx, |state, cx| {
                state.threads.entry(session_id.clone()).or_default().queue = Some(notification);
                cx.emit(HostConnectionEvent::MessageQueueChanged(session_id.clone()));
            });
            if let Ok(thread) = session_thread(context, &session_id)
                && let Some(thread) = thread.upgrade()
            {
                cx.update(|cx| mirror_message_queue(&state, &thread, cx));
            }
        },
    );
}

/// Shows the Host's queue for the Thread, whose messages the Host sends.
pub(crate) fn mirror_message_queue(
    state: &Entity<HostConnectionState>,
    thread: &Entity<AcpThread>,
    cx: &mut App,
) {
    let queue = state
        .read(cx)
        .thread(thread.read(cx).session_id())
        .and_then(|thread| thread.queue.clone());
    thread.update(cx, |thread, cx| {
        thread.update_message_queue(cx, |message_queue| match queue {
            Some(queue) => message_queue.mirror_remote(
                queue
                    .messages
                    .into_iter()
                    .map(|message| (RemoteQueueId(message.id), message.content)),
                queue.paused,
            ),
            None => message_queue.keep_remotely(),
        })
    });
}

/// Keeps the GitHub fields of a Thread record the Host sent. A record
/// without them has none.
pub(crate) fn dispatch_thread_record(
    dispatch_tx: &mpsc::UnboundedSender<ForegroundWork>,
    state: Option<&Entity<HostConnectionState>>,
    notification: ThreadRecordNotification,
) {
    let Some(state) = state else {
        return;
    };
    let session = notification.session;
    let Some(session_id) = session
        .get("sessionId")
        .and_then(Value::as_str)
        .map(|session_id| acp::SessionId::new(session_id))
    else {
        return;
    };
    let github = match zed_meta::param(&session, zed_meta::GITHUB) {
        Some(github) => match serde_json::from_value::<ThreadGitHub>(github.clone()) {
            Ok(github) => github,
            Err(error) => {
                log::warn!("ignoring GitHub fields Zed can't read from the Host: {error}");
                return;
            }
        },
        None => ThreadGitHub::default(),
    };
    enqueue_notification(
        dispatch_tx,
        (state.clone(), session_id, github),
        |(state, session_id, github), cx: &mut AsyncApp, _| {
            state.update(cx, |state, cx| state.set_github(session_id, github, cx));
        },
    );
}

pub(crate) fn dispatch_notice(
    dispatch_tx: &mpsc::UnboundedSender<ForegroundWork>,
    state: Option<&Entity<HostConnectionState>>,
    notice: HostNotice,
) {
    let Some(state) = state else {
        return;
    };
    if notice == HostNotice::Unknown {
        return;
    }
    enqueue_notification(
        dispatch_tx,
        (state.clone(), notice),
        |(state, notice), cx: &mut AsyncApp, _| {
            state.update(cx, |state, cx| {
                if !state.notices.contains(&notice) {
                    state.notices.push(notice.clone());
                }
                cx.emit(HostConnectionEvent::Notice(notice));
            });
        },
    );
}
