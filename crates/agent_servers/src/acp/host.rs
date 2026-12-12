//! Zed's side of a Host connection (ADR 0012). In a remote project, an agent
//! that speaks ACP v2 runs in the remote's Host, and Zed Attaches to its
//! Threads through `remote_server attach` instead of launching the agent.
//! Dropping the connection only Detaches: the Threads keep running.

use super::{ForegroundWork, enqueue_notification, session_thread};
use acp_thread::AcpThread;
use agent_client_protocol::{Client, DynConnectTo, v2::schema as acp};
use anyhow::Result;
use collections::HashMap;
use futures::channel::mpsc;
use gpui::{App, AsyncApp, Entity, EventEmitter, Global};
use project::{AgentId, Project};
use remote::CommandTemplate;
use serde::Deserialize;
use std::rc::Rc;

pub use host::{
    HostNotice, MessageQueueNotification, QueuedMessage, ThreadStatus, ThreadStatusNotification,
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
        let replay = meta?.get("zed")?.get("replay")?;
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

/// What the Host told this connection about its Threads and itself.
pub struct HostConnectionState {
    agent_id: AgentId,
    threads: HashMap<acp::SessionId, HostThread>,
    notices: Vec<HostNotice>,
}

#[derive(Default)]
pub struct HostThread {
    pub status: Option<ThreadStatusNotification>,
    pub queue: Option<MessageQueueNotification>,
    pub replay: Option<ReplayPage>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum HostConnectionEvent {
    ThreadStatusChanged(acp::SessionId),
    MessageQueueChanged(acp::SessionId),
    Notice(HostNotice),
}

impl EventEmitter<HostConnectionEvent> for HostConnectionState {}

impl HostConnectionState {
    pub(crate) fn new(agent_id: AgentId) -> Self {
        Self {
            agent_id,
            threads: HashMap::default(),
            notices: Vec::new(),
        }
    }

    pub fn agent_id(&self) -> &AgentId {
        &self.agent_id
    }

    pub fn thread(&self, session_id: &acp::SessionId) -> Option<&HostThread> {
        self.threads.get(session_id)
    }

    pub fn status(&self, session_id: &acp::SessionId) -> Option<ThreadStatus> {
        Some(self.threads.get(session_id)?.status.as_ref()?.status)
    }

    pub fn notices(&self) -> &[HostNotice] {
        &self.notices
    }

    pub(crate) fn set_replay(&mut self, session_id: acp::SessionId, replay: Option<ReplayPage>) {
        self.threads.entry(session_id).or_default().replay = replay;
    }
}

pub(crate) fn dispatch_thread_status(
    dispatch_tx: &mpsc::UnboundedSender<ForegroundWork>,
    state: &Entity<HostConnectionState>,
    notification: ThreadStatusNotification,
) {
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
    state: &Entity<HostConnectionState>,
    notification: MessageQueueNotification,
) {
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
                    .map(|message| (message.id, message.content)),
                queue.paused,
            ),
            None => message_queue.keep_remotely(),
        })
    });
}

pub(crate) fn dispatch_notice(
    dispatch_tx: &mpsc::UnboundedSender<ForegroundWork>,
    state: &Entity<HostConnectionState>,
    notice: HostNotice,
) {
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
