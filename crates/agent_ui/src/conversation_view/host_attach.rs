//! Zed's side of Threads that run in a remote's Host (ADR 0012). Zed
//! Attaches to them through an ACP v2 connection, and closing a view or
//! quitting only Detaches.

use super::{
    AuthState, ConversationView, ServerState, StateChange, ThreadView, UsageLimitContinuationPhase,
};
use crate::agent_connection_store::AgentConnectionEntry;
use crate::thread_metadata_store::ThreadId;
use acp_thread::{AcpThread, AgentConnection, AgentThreadEntry};
use agent_client_protocol::v2::schema as acp;
use agent_servers::{
    AcpV2Connection, HostConnectionEvent, HostConnectionState, HostNotice, HostThreadStatus,
    ReplayPage,
};
use claude_limits::CONTINUE_DELAY_AFTER_RESET;
use gpui::{
    App, AppContext as _, Context, Entity, Global, ListOffset, SharedString, Subscription,
    TaskExt as _, Window, px,
};
use project::Project;
use remote::{RemoteClientEvent, RemoteConnectionIdentity};
use std::rc::Rc;
use util::ResultExt as _;
use workspace::{
    Workspace,
    notifications::{
        DetachAndPromptErr as _, NotificationId, simple_message_notification::MessageNotification,
    },
};

/// The connection, when its agent runs in a Host.
pub(crate) fn host_connection(connection: &Rc<dyn AgentConnection>) -> Option<Rc<AcpV2Connection>> {
    connection
        .clone()
        .downcast::<AcpV2Connection>()
        .filter(|connection| connection.host().is_some())
}

pub(crate) fn is_host_connection(connection: &Rc<dyn AgentConnection>) -> bool {
    host_connection(connection).is_some()
}

/// Tells the Host which Zed Thread a session belongs to, before the session
/// is resumed (`resume_session_id`) or created.
pub(super) fn send_zed_thread_id(
    connection: &Rc<dyn AgentConnection>,
    resume_session_id: Option<&acp::SessionId>,
    thread_id: ThreadId,
) {
    let Some(host) = host_connection(connection) else {
        return;
    };
    match resume_session_id {
        Some(session_id) => {
            host.set_zed_thread_id_for_resume(session_id, thread_id.to_key_string())
        }
        None => host.set_zed_thread_id_for_new_session(thread_id.to_key_string()),
    }
}

/// How the Host continues one of its Threads after a usage limit, while it
/// waits for the limit to reset.
pub(super) fn usage_limit_phase(
    thread: &Entity<AcpThread>,
    cx: &App,
) -> Option<UsageLimitContinuationPhase> {
    let thread = thread.read(cx);
    let connection = host_connection(thread.connection())?;
    let status = connection
        .host()?
        .read(cx)
        .thread(thread.session_id())?
        .status
        .as_ref()?;
    if status.status != HostThreadStatus::WaitingForUsageReset {
        return None;
    }
    Some(if status.reset_time_unknown {
        UsageLimitContinuationPhase::ResetTimeUnknown
    } else if let Some(resets_at) = status.resets_at {
        UsageLimitContinuationPhase::Scheduled {
            resume_at: resets_at + CONTINUE_DELAY_AFTER_RESET,
        }
    } else {
        UsageLimitContinuationPhase::FindingResetTime
    })
}

/// Stop is what cancels a Host's pending continue.
pub(super) fn stop_usage_limit_wait(thread: &Entity<AcpThread>, cx: &mut App) {
    let thread = thread.read(cx);
    let connection = thread.connection().clone();
    let session_id = thread.session_id().clone();
    connection.cancel(&session_id, cx).log_err();
}

/// The turns the Thread's last replay from the Host covered.
fn replay_page(
    connection: &AcpV2Connection,
    session_id: &acp::SessionId,
    cx: &App,
) -> Option<ReplayPage> {
    connection.host()?.read(cx).thread(session_id)?.replay
}

/// Host notices already shown, by the remote they're about. Each shows once
/// per remote, however many connections report it.
#[derive(Default)]
struct ShownHostNotices(Vec<(Option<RemoteConnectionIdentity<'static>>, HostNotice)>);

impl Global for ShownHostNotices {}

pub(crate) fn show_host_notice(
    notice: &HostNotice,
    project: &Entity<Project>,
    workspace: &Entity<Workspace>,
    cx: &mut App,
) {
    let message: SharedString = match notice {
        HostNotice::LogindKillsHost => crate::host_thread_list::LOGIND_KILLS_HOST_WARNING.into(),
        HostNotice::Unknown => return,
    };
    let remote = project
        .read(cx)
        .remote_connection_identity(cx)
        .map(RemoteConnectionIdentity::into_owned);
    let shown = &mut cx.default_global::<ShownHostNotices>().0;
    let key = (remote, notice.clone());
    if shown.contains(&key) {
        return;
    }
    let (remote, _) = &key;
    let id = NotificationId::composite::<ShownHostNotices>(SharedString::from(format!(
        "{remote:?}-{notice:?}"
    )));
    shown.push(key);
    workspace.update(cx, |workspace, cx| {
        workspace.show_notification(id, cx, |cx| {
            cx.new(|cx| MessageNotification::new(message.clone(), cx))
        });
    });
}

/// Hosts already offered a restart, by the remote and the version the Host
/// runs.
#[derive(Default)]
struct OfferedHostRestarts(Vec<(Option<RemoteConnectionIdentity<'static>>, String)>);

impl Global for OfferedHostRestarts {}

/// Offers to restart a Host that runs an older version than the newest
/// installed for its channel, once per remote and Host version. A Host with
/// nothing newer installed, such as the one started after the restart,
/// takes the offer back.
pub(crate) fn show_host_version(
    connection: &Rc<AcpV2Connection>,
    project: &Entity<Project>,
    workspace: &Entity<Workspace>,
    cx: &mut App,
) {
    let Some(version) = connection.host_version() else {
        return;
    };
    let remote = project
        .read(cx)
        .remote_connection_identity(cx)
        .map(RemoteConnectionIdentity::into_owned);
    let id =
        NotificationId::composite::<OfferedHostRestarts>(SharedString::from(format!("{remote:?}")));
    let offered = &mut cx.default_global::<OfferedHostRestarts>().0;
    let Some(newer_version) = version.newer_installed_version else {
        offered.retain(|(offered_remote, _)| offered_remote != &remote);
        workspace.update(cx, |workspace, cx| workspace.dismiss_notification(&id, cx));
        return;
    };
    let key = (remote, version.version);
    if offered.contains(&key) {
        return;
    }
    let message = format!(
        "Agent Threads on this remote run in a Host of version {}, and {newer_version} is \
         installed. Restart the Host once no Thread is running or waiting to update it.",
        key.1
    );
    offered.push(key);
    let connection = Rc::downgrade(connection);
    workspace.update(cx, |workspace, cx| {
        workspace.show_notification(id, cx, |cx| {
            cx.new(|cx| {
                MessageNotification::new(message, cx)
                    .primary_message("Restart Host when idle")
                    .primary_on_click(move |window, cx| {
                        if let Some(connection) = connection.upgrade() {
                            if let Some(host) = connection.host() {
                                host.read(cx).restart_when_idle(cx).detach_and_prompt_err(
                                    "Couldn't ask the Host to restart",
                                    window,
                                    cx,
                                    |_, _, _| None,
                                );
                            }
                        }
                    })
            })
        });
    });
}

/// A Host Thread's replay that starts a page earlier than the one shown.
#[derive(Clone, Copy)]
pub(super) struct EarlierHostPage {
    pub(super) from_turn: usize,
    /// The turn that was at the top, counted from `from_turn`.
    turn_in_view: usize,
}

impl EarlierHostPage {
    fn keep_in_view(&self, view: &Entity<ThreadView>, cx: &mut App) {
        let item_index = view
            .read(cx)
            .thread
            .read(cx)
            .entries()
            .iter()
            .enumerate()
            .filter(|(_, entry)| matches!(entry, AgentThreadEntry::UserMessage(_)))
            .nth(self.turn_in_view)
            .map(|(index, _)| index);
        if let Some(item_index) = item_index {
            view.update(cx, |view, _| {
                view.list_state.scroll_to(ListOffset {
                    item_ix: item_index,
                    offset_in_item: px(0.),
                });
            });
        }
    }
}

impl ConversationView {
    /// A Host Thread that failed to load because the remote went away
    /// Attaches again once the remote is back.
    pub(super) fn attach_again_on_reconnect(
        project: &Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Subscription> {
        let remote_client = project.read(cx).remote_client()?;
        Some(cx.subscribe_in(
            &remote_client,
            window,
            |this, _remote_client, event: &RemoteClientEvent, window, cx| {
                if matches!(event, RemoteClientEvent::Reconnected)
                    && this.host_subscription.is_some()
                    && matches!(this.server_state, ServerState::LoadError { .. })
                {
                    this.retry_connection(window, cx);
                }
            },
        ))
    }

    /// What the Host reports about this view's Threads, when its agent runs
    /// in a Host.
    #[cfg(test)]
    pub(crate) fn host_connection_state(&self) -> Option<Entity<HostConnectionState>> {
        let connection = self.request_elicitation_connection()?;
        host_connection(&connection)?.host().cloned()
    }

    #[cfg(test)]
    pub(crate) fn load_error_message(&self) -> Option<String> {
        match &self.server_state {
            ServerState::LoadError {
                error: acp_thread::LoadError::Other(message),
            } => Some(message.to_string()),
            ServerState::LoadError { error } => Some(format!("{error:?}")),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn shows_sign_in(&self) -> bool {
        self.as_connected()
            .is_some_and(|connected| !connected.auth_state.is_ok())
    }

    #[cfg(test)]
    pub(crate) fn finish_terminal_sign_in_for_tests(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(connection) = self.request_elicitation_connection() {
            self.terminal_sign_in_finished(&connection, window, cx);
        }
    }

    /// Follows what the Host reports about this Thread, when its agent runs
    /// in a Host.
    /// Also loads earlier pages of the Thread's history as the view
    /// scrolls up, and keeps the turn that was at the top of a page just
    /// loaded in view.
    pub(super) fn observe_host(
        &mut self,
        connection: &Rc<dyn AgentConnection>,
        view: &Entity<ThreadView>,
        earlier_page: Option<EarlierHostPage>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let host_connection = host_connection(connection);
        let host = host_connection
            .as_ref()
            .and_then(|connection| connection.host().cloned());
        let (Some(host_connection), Some(host)) = (host_connection, host) else {
            self.host_subscription = None;
            return;
        };
        if let Some(page) = earlier_page {
            page.keep_in_view(view, cx);
        }
        self.load_earlier_pages_at_top(&host_connection, view, cx);
        for notice in host.read(cx).notices().to_vec() {
            self.show_host_notice(&notice, cx);
        }
        if let Some(workspace) = self.workspace.upgrade() {
            show_host_version(&host_connection, &self.project, &workspace, cx);
        }
        self.show_host_sign_in(&host, cx);
        self.host_subscription = Some(cx.subscribe_in(
            &host,
            window,
            |this, host, event, _window, cx| match event {
                HostConnectionEvent::Notice(notice) => this.show_host_notice(notice, cx),
                HostConnectionEvent::ThreadStatusChanged(session_id)
                    if this.root_session_id.as_ref() == Some(session_id) =>
                {
                    this.show_host_sign_in(host, cx);
                    // The Thread's usage-limit message shows the Host's wait.
                    if let Some(view) = this.root_thread_view() {
                        view.update(cx, |_, cx| cx.notify());
                    }
                }
                HostConnectionEvent::ThreadStatusChanged(_)
                | HostConnectionEvent::MessageQueueChanged(_)
                | HostConnectionEvent::Connected
                | HostConnectionEvent::ThreadGitHubChanged(_) => {}
            },
        ));
    }

    fn show_host_notice(&self, notice: &HostNotice, cx: &mut Context<Self>) {
        if let Some(workspace) = self.workspace.upgrade() {
            show_host_notice(notice, &self.project, &workspace, cx);
        }
    }

    /// A message the Host sent failed because the agent needs sign-in: show
    /// Zed's sign-in, which goes through the Host.
    fn show_host_sign_in(&mut self, host: &Entity<HostConnectionState>, cx: &mut Context<Self>) {
        let Some(session_id) = self.root_session_id.clone() else {
            return;
        };
        if host.read(cx).status(&session_id) != Some(HostThreadStatus::NeedsSignIn) {
            return;
        }
        let Some(connected) = self.as_connected_mut() else {
            return;
        };
        if !matches!(connected.auth_state, AuthState::Ok) {
            return;
        }
        connected.auth_state = AuthState::Unauthenticated {
            pending_auth_method: None,
            description: None,
        };
        cx.emit(StateChange);
        cx.notify();
    }

    /// Scrolling to the top of a Host Thread whose replay started after its
    /// first turn loads the page before it.
    fn load_earlier_pages_at_top(
        &self,
        host: &Rc<AcpV2Connection>,
        view: &Entity<ThreadView>,
        cx: &mut Context<Self>,
    ) {
        let session_id = view.read(cx).thread.read(cx).session_id().clone();
        let has_earlier_page = replay_page(host, &session_id, cx)
            .is_some_and(|page| page.previous_page_start().is_some());
        if !has_earlier_page {
            return;
        }
        let this = cx.weak_entity();
        view.read(cx)
            .list_state
            .set_scroll_handler(move |event, window, cx| {
                if event.visible_range.start != 0 || !event.is_scrolled {
                    return;
                }
                let this = this.clone();
                // The handler runs while the list is borrowed, and loading
                // the page replaces the list.
                window.defer(cx, move |window, cx| {
                    this.update(cx, |this, cx| this.load_earlier_host_page(window, cx))
                        .log_err();
                });
            });
    }

    /// Replaces a Host Thread with a replay that starts one page earlier,
    /// keeping the turn that was at the top in view. `AcpThread` only appends,
    /// so the earlier page goes into a new one.
    pub(crate) fn load_earlier_host_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(connected) = self.as_connected() else {
            return;
        };
        let Some(host) = host_connection(&connected.connection) else {
            return;
        };
        let Some(view) = self.root_thread_view() else {
            return;
        };
        let thread = view.read(cx).thread.read(cx);
        let session_id = thread.session_id().clone();
        let work_dirs = thread.work_dirs().cloned();
        let title = thread.title();
        let Some(page) = replay_page(&host, &session_id, cx) else {
            return;
        };
        let Some(from_turn) = page.previous_page_start() else {
            return;
        };
        let state = Self::initial_state(
            self.agent.clone(),
            self.connection_store.clone(),
            self.connection_key.clone(),
            Some(session_id),
            work_dirs,
            title,
            self.project.clone(),
            None,
            false,
            Some(EarlierHostPage {
                from_turn,
                turn_in_view: page.from_turn - from_turn,
            }),
            window,
            cx,
        );
        self.set_server_state(state, cx);
    }

    /// The Host keeps the Thread running while nothing is Attached, so a lost
    /// connection only needs Attaching again.
    pub(super) fn attach_to_host_again(
        &mut self,
        lost: Rc<dyn AgentConnection>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let store = self.connection_store.read(cx);
        if store.is_shut_down() {
            return;
        }
        let current = store
            .entry(&self.connection_key)
            .and_then(|entry| match entry.read(cx) {
                AgentConnectionEntry::Connected(state) => Some(state.connection.clone()),
                AgentConnectionEntry::Connecting { .. } | AgentConnectionEntry::Error { .. } => {
                    None
                }
            });
        if current.is_some_and(|current| Rc::ptr_eq(&current, &lost)) {
            self.retry_connection(window, cx);
        } else {
            self.reset(window, cx);
        }
    }

    pub(super) fn terminal_sign_in_finished(
        &mut self,
        connection: &Rc<dyn AgentConnection>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The agent didn't see a terminal sign-in, so the Host sends the
        // messages it kept only once Zed tells it.
        if let Some(host) = host_connection(connection) {
            if let Some(host) = host.host() {
                host.read(cx).send_signed_in(cx).detach_and_log_err(cx);
            }
        }
        self.authentication_succeeded(window, cx);
    }
}
