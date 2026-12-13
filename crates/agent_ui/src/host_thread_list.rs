//! What the sidebar shows of remote Hosts' Threads (ADR 0012). While a
//! window for one of its projects is open, Zed keeps a Thread list
//! connection to each remote's Host: it lists every Thread there with its
//! status, without replaying any, and follows changes. Listed Threads are
//! kept as sidebar rows and their last known status is saved, so they keep
//! showing while the Host is unreachable. Each connect replaces what Zed
//! kept, but only with a complete list. Rename and archive of a listed
//! Thread go to the Host, and are unavailable while it's unreachable.
//! Remote Threads this Zed app saved before the Host stay listed, read-only
//! and marked as not on the Host, until resuming one brings it in.
//! Zed also keeps each remote's Host id, so the sidebar groups projects by
//! Host the same way while a Host is unreachable, and what the Host last said
//! about itself (its notices and version) for the sidebar's Host header.

use crate::Agent;
use crate::agent_panel::AgentPanel;
use crate::system_notifications::{self, NotificationTag};
use crate::thread_metadata_store::{ThreadId, ThreadMetadata, ThreadMetadataStore};
use agent_client_protocol::v2::schema as acp;
pub use agent_servers::{HostNotice, HostThreadStatus, HostVersion};
use agent_servers::{HostThreadListEvent, HostThreads, ListedThread};
use agent_settings::AgentSettings;
use anyhow::{Result, anyhow};
use chrono::{DateTime, Utc};
use claude_limits::CONTINUE_DELAY_AFTER_RESET;
use collections::{HashMap, HashSet};
use db::{
    sqlez::{domain::Domain, statement::Statement, thread_safe_connection::ThreadSafeConnection},
    sqlez_macros::sql,
};
use futures::{FutureExt as _, future::Shared};
use gpui::{
    App, AppContext as _, AsyncApp, Context, Entity, EntityId, Global, SharedString, Subscription,
    Task, TaskExt as _, WeakEntity,
};
pub use agent_servers::HostId;
use project::{AgentId, Project, WorktreePaths};
use remote::{RemoteClientEvent, RemoteConnectionOptions};
use serde::{Deserialize, Serialize};
use settings::{NotifyWhenAgentWaiting, Settings as _};
use std::{future::Future, path::PathBuf, rc::Rc, time::Duration};
use util::{ResultExt as _, path_list::PathList};
use workspace::{MultiWorkspace, Workspace};

pub const LOGIND_KILLS_HOST_WARNING: &str = "Agent Threads on this remote stop when you \
    disconnect: systemd-logind ends your processes when your last session ends. Run \
    `loginctl enable-linger` on the remote to keep them running.";

/// How long Zed waits before Attaching to an unreachable Host again, at
/// first and at most. A reconnected remote retries right away.
const FIRST_RETRY_DELAY: Duration = Duration::from_secs(5);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);

pub fn init(cx: &mut App) {
    let list = cx.new(HostThreadList::new);
    cx.set_global(GlobalHostThreadList(list.clone()));
    cx.observe_new(move |workspace: &mut Workspace, window, cx| {
        if window.is_none() {
            return;
        }
        let workspace_entity = cx.entity();
        let project = workspace.project().clone();
        list.update(cx, |list, cx| list.track(&workspace_entity, &project, cx));
    })
    .detach();
}

struct GlobalHostThreadList(Entity<HostThreadList>);

impl Global for GlobalHostThreadList {}

/// A listed Thread's status, as the sidebar shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedThreadStatus {
    pub status: HostThreadStatus,
    /// While waiting for the usage reset, when the limit resets, if known.
    pub resets_at: Option<DateTime<Utc>>,
    /// While waiting for the usage reset: the Host couldn't find out when the
    /// limit resets, so it won't continue the Thread.
    pub reset_time_unknown: bool,
    /// Zed isn't connected to the Host, so this is the status it last heard.
    pub last_known: bool,
}

impl ListedThreadStatus {
    /// What a usage-limit wait shows: when the Host continues the Thread, or
    /// that it won't because the reset time is unknown.
    pub fn usage_limit_label(&self) -> Option<String> {
        if self.status != HostThreadStatus::WaitingForUsageReset {
            return None;
        }
        Some(if self.reset_time_unknown {
            "Usage limit, reset time unknown".to_string()
        } else if let Some(resets_at) = self.resets_at {
            format!(
                "Waiting for usage reset, continues {}",
                crate::conversation_view::format_continuation_time(
                    resets_at + CONTINUE_DELAY_AFTER_RESET
                )
            )
        } else {
            "Waiting for usage reset".to_string()
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SavedStatus {
    status: HostThreadStatus,
    #[serde(default)]
    resets_at: Option<DateTime<Utc>>,
    #[serde(default)]
    reset_time_unknown: bool,
}

/// How Zed is connected to a remote's Host, as the sidebar's Host header
/// shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostConnection {
    Connected,
    Connecting,
    /// A window on the remote is open, but Zed can't reach its Host.
    Unreachable,
    /// No window on the remote is open, so Zed doesn't connect to its Host.
    NotConnected,
}

/// What the sidebar shows of a remote's Host itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostSummary {
    pub connection: HostConnection,
    /// What the Host last told Zed about itself.
    pub notices: Vec<HostNotice>,
    pub version: Option<HostVersion>,
    /// Zed asked the Host to restart once it's idle.
    pub restart_requested: bool,
}

pub struct HostThreadList {
    hosts: Vec<RemoteHost>,
    /// Each remote's Host id, by the remote's connection key, so Hosts group
    /// the same way while unreachable.
    host_ids: HashMap<RemoteKey, HostId>,
    /// Agents Zed launched directly on a remote with a Host, because they
    /// only speak ACP v1, by the remote's key. Their Threads are never on the
    /// Host.
    launched_directly: HashSet<(RemoteKey, AgentId)>,
    /// Threads listed from a Host, by Zed's id, with their last known status.
    listed: HashMap<ThreadId, SavedStatus>,
    /// "Thread needs you" notifications shown for listed Threads.
    notifications: HashMap<ThreadId, NotificationTag>,
    db: HostThreadListDb,
    loaded: Shared<Task<()>>,
}

struct RemoteHost {
    remote: Option<RemoteConnectionOptions>,
    /// The open windows' workspaces on this remote, with what Zed follows
    /// of each.
    workspaces: Vec<(EntityId, Vec<Subscription>)>,
    state: RemoteHostState,
    retry_delay: Duration,
    /// Zed has listed this remote's Host since the window opened.
    has_host: bool,
    notices: Vec<HostNotice>,
    version: Option<HostVersion>,
    restart_requested: bool,
}

enum RemoteHostState {
    Connecting {
        _task: Task<()>,
    },
    Connected {
        list: Rc<agent_servers::HostThreadListConnection>,
        _events: Task<()>,
    },
    /// Retries after a delay.
    Unreachable {
        _retry: Task<()>,
    },
    /// The remote can't run a Host, so its agents are launched directly.
    NoHost,
}

impl HostThreadList {
    pub fn global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalHostThreadList>()
            .map(|global| global.0.clone())
    }

    fn new(cx: &mut Context<Self>) -> Self {
        let db = HostThreadListDb::global(cx);
        let loaded = cx
            .spawn({
                let db = db.clone();
                async move |this, cx| {
                    let saved = cx
                        .background_spawn(async move {
                            anyhow::Ok((db.list()?, db.host_ids()?, db.launched_directly()?))
                        })
                        .await;
                    let Some((saved, host_ids, launched_directly)) = saved.log_err() else {
                        return;
                    };
                    this.update(cx, |this, cx| {
                        for (thread_id, status) in saved {
                            this.listed.entry(thread_id).or_insert(status);
                        }
                        for (remote, host_id) in host_ids {
                            this.host_ids.entry(remote).or_insert(host_id);
                        }
                        this.launched_directly.extend(launched_directly);
                        cx.notify();
                    })
                    .log_err();
                }
            })
            .shared();
        Self {
            hosts: Vec::new(),
            host_ids: HashMap::default(),
            launched_directly: HashSet::default(),
            listed: HashMap::default(),
            notifications: HashMap::default(),
            db,
            loaded,
        }
    }

    /// The status of a Thread listed from its Host, or `None` for any other
    /// Thread.
    pub fn status(&self, thread: &ThreadMetadata) -> Option<ListedThreadStatus> {
        let saved = self.listed.get(&thread.thread_id)?;
        Some(ListedThreadStatus {
            status: saved.status,
            resets_at: saved.resets_at,
            reset_time_unknown: saved.reset_time_unknown,
            last_known: self.connected_list(thread).is_none(),
        })
    }

    /// Whether the Thread can be renamed or archived now: one listed from a
    /// Host only while Zed is connected to that Host, and one from before the
    /// Host not until it's resumed.
    pub fn can_change(&self, thread: &ThreadMetadata) -> bool {
        if self.listed.contains_key(&thread.thread_id) {
            self.connected_list(thread).is_some()
        } else {
            !self.is_from_before_the_host(thread)
        }
    }

    /// Whether the Thread is a remote one this Zed app saved before the
    /// remote had a Host, so it isn't on the Host until it's resumed.
    pub fn is_from_before_the_host(&self, thread: &ThreadMetadata) -> bool {
        thread.session_id.is_some()
            && !self.listed.contains_key(&thread.thread_id)
            && self
                .host(thread.remote_connection.as_ref())
                .is_some_and(|host| host.has_host)
            && !self.launched_directly.contains(&(
                RemoteKey::of(thread.remote_connection.as_ref()),
                thread.agent_id.clone(),
            ))
    }

    /// Notes whether Zed's connection to `agent_id` on `remote` goes through
    /// the remote's Host. One that doesn't is to an agent that only speaks
    /// ACP v1, so its Threads are never on the Host.
    pub(crate) fn connected_to_agent(
        &mut self,
        remote: Option<&RemoteConnectionOptions>,
        agent_id: AgentId,
        through_host: bool,
        cx: &mut Context<Self>,
    ) {
        let reaches_a_host = self
            .host(remote)
            .is_some_and(|host| !matches!(host.state, RemoteHostState::NoHost));
        let key = (RemoteKey::of(remote), agent_id);
        let launched_directly = reaches_a_host && !through_host;
        if launched_directly == self.launched_directly.contains(&key) {
            return;
        }
        let db = self.db.clone();
        if launched_directly {
            self.launched_directly.insert(key.clone());
            cx.background_spawn(async move { db.save_launched_directly(key.0, key.1).await })
                .detach_and_log_err(cx);
        } else {
            self.launched_directly.remove(&key);
            cx.background_spawn(async move { db.forget_launched_directly(key.0, key.1).await })
                .detach_and_log_err(cx);
        }
        cx.notify();
    }

    /// The id of the remote's Host, as Zed last heard it.
    pub fn host_id(&self, remote: &RemoteConnectionOptions) -> Option<&HostId> {
        self.host_ids.get(&RemoteKey::of(Some(remote)))
    }

    /// The state of the remote's Host, or `None` when Zed knows of no Host
    /// there: local projects, and remotes that can't run one.
    pub fn host_summary(&self, remote: &RemoteConnectionOptions) -> Option<HostSummary> {
        let Some(host) = self.host(Some(remote)) else {
            return self.host_id(remote).map(|_| HostSummary {
                connection: HostConnection::NotConnected,
                notices: Vec::new(),
                version: None,
                restart_requested: false,
            });
        };
        let connection = match &host.state {
            RemoteHostState::Connected { .. } => HostConnection::Connected,
            RemoteHostState::Connecting { .. } => HostConnection::Connecting,
            RemoteHostState::Unreachable { .. } => HostConnection::Unreachable,
            RemoteHostState::NoHost => return None,
        };
        Some(HostSummary {
            connection,
            notices: host.notices.clone(),
            version: host.version.clone(),
            restart_requested: host.restart_requested,
        })
    }

    /// Asks the remote's Host to restart once no Thread is running or
    /// waiting, so that it runs the newest version installed.
    pub fn restart_host_when_idle(
        &mut self,
        remote: &RemoteConnectionOptions,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let Some(host) = self.host_mut(Some(remote)) else {
            return Task::ready(Err(anyhow!("Zed isn't connected to the remote's Host")));
        };
        let RemoteHostState::Connected { list, .. } = &host.state else {
            return Task::ready(Err(anyhow!("Zed isn't connected to the remote's Host")));
        };
        let restart = list.restart_when_idle();
        let remote = remote.clone();
        cx.spawn(async move |this, cx| {
            restart.await?;
            this.update(cx, |this, cx| {
                if let Some(host) = this.host_mut(Some(&remote)) {
                    host.restart_requested = true;
                    cx.notify();
                }
            })
        })
    }

    pub fn is_listed(&self, thread_id: ThreadId) -> bool {
        self.listed.contains_key(&thread_id)
    }

    /// Whether Zed is connected to the Host of `remote`.
    pub fn is_connected(&self, remote: Option<&RemoteConnectionOptions>) -> bool {
        self.host(remote)
            .is_some_and(|host| matches!(host.state, RemoteHostState::Connected { .. }))
    }

    /// Renames a listed Thread on its Host, or `None` for a Thread that
    /// isn't listed from one. `None` as the title brings back the agent's.
    pub(crate) fn rename(
        &self,
        thread: &ThreadMetadata,
        title: Option<String>,
    ) -> Option<Result<impl Future<Output = Result<()>> + 'static>> {
        if !self.is_listed(thread.thread_id) {
            return None;
        }
        Some(
            self.listed_change(thread)
                .map(|(list, session_id)| list.rename(&thread.agent_id, &session_id, title)),
        )
    }

    /// Archives or unarchives a listed Thread on its Host, or `None` for a
    /// Thread that isn't listed from one.
    pub(crate) fn set_archived(
        &self,
        thread: &ThreadMetadata,
        archived: bool,
    ) -> Option<Result<impl Future<Output = Result<()>> + 'static>> {
        if !self.is_listed(thread.thread_id) {
            return None;
        }
        Some(
            self.listed_change(thread).map(|(list, session_id)| {
                list.set_archived(&thread.agent_id, &session_id, archived)
            }),
        )
    }

    fn listed_change(
        &self,
        thread: &ThreadMetadata,
    ) -> Result<(Rc<agent_servers::HostThreadListConnection>, acp::SessionId)> {
        let session_id = thread
            .session_id
            .clone()
            .ok_or_else(|| anyhow!("A draft isn't on the Host"))?;
        let list = self
            .connected_list(thread)
            .ok_or_else(|| anyhow!("The remote is unreachable, so its Threads can't change"))?;
        Ok((list, session_id))
    }

    fn connected_list(
        &self,
        thread: &ThreadMetadata,
    ) -> Option<Rc<agent_servers::HostThreadListConnection>> {
        match &self.host(thread.remote_connection.as_ref())?.state {
            RemoteHostState::Connected { list, .. } => Some(list.clone()),
            RemoteHostState::Connecting { .. }
            | RemoteHostState::Unreachable { .. }
            | RemoteHostState::NoHost => None,
        }
    }

    fn host(&self, remote: Option<&RemoteConnectionOptions>) -> Option<&RemoteHost> {
        self.hosts
            .iter()
            .find(|host| same_remote(host.remote.as_ref(), remote))
    }

    fn host_mut(&mut self, remote: Option<&RemoteConnectionOptions>) -> Option<&mut RemoteHost> {
        self.hosts
            .iter_mut()
            .find(|host| same_remote(host.remote.as_ref(), remote))
    }

    /// Follows a window's workspace: Zed connects to its remote's Host while
    /// any such window is open.
    fn track(
        &mut self,
        workspace: &Entity<Workspace>,
        project: &Entity<Project>,
        cx: &mut Context<Self>,
    ) {
        let remote = project.read(cx).remote_connection_options(cx).cloned();
        let workspace_id = workspace.entity_id();
        let mut subscriptions = vec![cx.observe_release(workspace, {
            let remote = remote.clone();
            move |this, _, cx| this.window_closed(remote.as_ref(), workspace_id, cx)
        })];
        if let Some(remote_client) = project.read(cx).remote_client() {
            let remote = remote.clone();
            subscriptions.push(cx.subscribe(
                &remote_client,
                move |this, _, event: &RemoteClientEvent, cx| {
                    if matches!(event, RemoteClientEvent::Reconnected) {
                        this.reconnect_if_unreachable(remote.as_ref(), cx);
                    }
                },
            ));
        }
        if self.host(remote.as_ref()).is_none() {
            self.hosts.push(RemoteHost {
                remote: remote.clone(),
                workspaces: Vec::new(),
                state: RemoteHostState::Unreachable {
                    _retry: Task::ready(()),
                },
                retry_delay: FIRST_RETRY_DELAY,
                has_host: false,
                notices: Vec::new(),
                version: None,
                restart_requested: false,
            });
        }
        let Some(host) = self.host_mut(remote.as_ref()) else {
            return;
        };
        host.workspaces.push((workspace_id, subscriptions));
        if matches!(host.state, RemoteHostState::Unreachable { .. }) {
            self.connect(remote.as_ref(), project, cx);
        }
    }

    fn window_closed(
        &mut self,
        remote: Option<&RemoteConnectionOptions>,
        workspace_id: EntityId,
        cx: &mut Context<Self>,
    ) {
        let Some(host) = self.host_mut(remote) else {
            return;
        };
        host.workspaces.retain(|(id, _)| *id != workspace_id);
        if host.workspaces.is_empty() {
            // Dropping the connection Detaches from the Host.
            self.hosts
                .retain(|host| !same_remote(host.remote.as_ref(), remote));
            cx.notify();
        }
    }

    fn reconnect_if_unreachable(
        &mut self,
        remote: Option<&RemoteConnectionOptions>,
        cx: &mut Context<Self>,
    ) {
        let Some(host) = self.host_mut(remote) else {
            return;
        };
        if !matches!(host.state, RemoteHostState::Unreachable { .. }) {
            return;
        }
        host.retry_delay = FIRST_RETRY_DELAY;
        if let Some(project) = self.open_project(remote, cx) {
            self.connect(remote, &project, cx);
        }
    }

    /// A project of an open window on `remote`, to reach its Host through.
    fn open_project(
        &self,
        remote: Option<&RemoteConnectionOptions>,
        cx: &App,
    ) -> Option<Entity<Project>> {
        let host = self.host(remote)?;
        open_workspaces(cx)
            .into_iter()
            .find(|workspace| {
                host.workspaces
                    .iter()
                    .any(|(id, _)| *id == workspace.entity_id())
            })
            .map(|workspace| workspace.read(cx).project().clone())
    }

    fn connect(
        &mut self,
        remote: Option<&RemoteConnectionOptions>,
        project: &Entity<Project>,
        cx: &mut Context<Self>,
    ) {
        let Some(connecting) = agent_servers::connect_host_thread_list(project, cx) else {
            if let Some(host) = self.host_mut(remote) {
                host.state = RemoteHostState::NoHost;
                host.has_host = false;
            }
            cx.notify();
            return;
        };
        let remote_for_task = remote.cloned();
        let task = cx.spawn(async move |this, cx| {
            let remote = remote_for_task;
            let result = async {
                let (list, events) = connecting.await?;
                let list = Rc::new(list);
                let threads = list.list();
                anyhow::Ok((list, events, threads))
            }
            .await;
            let (list, events, threads) = match result {
                Ok(connected) => connected,
                Err(error) => {
                    log::info!("couldn't list the remote Host's Threads: {error:#}");
                    this.update(cx, |this, cx| this.unreachable(remote.as_ref(), cx))
                        .log_err();
                    return;
                }
            };
            Self::follow(this, remote, list, events, threads, cx).await;
        });
        if let Some(host) = self.host_mut(remote) {
            host.state = RemoteHostState::Connecting { _task: task };
        }
        cx.notify();
    }

    /// Takes the Host's list, then its changes, until the connection ends.
    /// Changes sent before the list arrived are applied before it.
    async fn follow(
        this: WeakEntity<Self>,
        remote: Option<RemoteConnectionOptions>,
        list: Rc<agent_servers::HostThreadListConnection>,
        events: async_channel::Receiver<HostThreadListEvent>,
        threads: impl Future<Output = Result<HostThreads>> + 'static,
        cx: &mut AsyncApp,
    ) {
        let mut threads = Box::pin(threads.fuse());
        let mut early_events = Vec::new();
        let threads = loop {
            futures::select_biased! {
                event = events.recv().fuse() => match event {
                    Ok(HostThreadListEvent::Closed) | Err(_) => {
                        this.update(cx, |this, cx| this.unreachable(remote.as_ref(), cx)).log_err();
                        return;
                    }
                    Ok(event) => early_events.push(event),
                },
                threads = threads => break threads,
            }
        };
        let threads = match threads {
            Ok(threads) => threads,
            Err(error) => {
                log::info!("couldn't list the remote Host's Threads: {error:#}");
                this.update(cx, |this, cx| this.unreachable(remote.as_ref(), cx))
                    .log_err();
                return;
            }
        };
        let loaded = this.read_with(cx, |this, cx| {
            let store =
                ThreadMetadataStore::try_global(cx).map(|store| store.read(cx).reload_task());
            (this.loaded.clone(), store)
        });
        let Ok((loaded, store_loaded)) = loaded else {
            return;
        };
        loaded.await;
        if let Some(store_loaded) = store_loaded {
            store_loaded.await;
        }
        let connected = this.update(cx, |this, cx| {
            if let Some(remote) = &remote
                && let Some(host_id) = list.host_id()
            {
                this.remember_host_id(remote, host_id, cx);
            }
            if let Some(host) = this.host_mut(remote.as_ref()) {
                host.notices.clear();
                host.version = list.host_version();
                host.restart_requested = false;
            }
            for event in early_events {
                this.handle_event(remote.as_ref(), event, cx);
            }
            this.replace(remote.as_ref(), threads, cx);
            let Some(host) = this.host_mut(remote.as_ref()) else {
                return false;
            };
            host.retry_delay = FIRST_RETRY_DELAY;
            host.has_host = true;
            let events_remote = remote.clone();
            host.state = RemoteHostState::Connected {
                list,
                _events: cx.spawn(async move |this, cx| {
                    while let Ok(event) = events.recv().await {
                        if matches!(event, HostThreadListEvent::Closed) {
                            break;
                        }
                        if this
                            .update(cx, |this, cx| {
                                this.handle_event(events_remote.as_ref(), event, cx)
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
                    this.update(cx, |this, cx| this.unreachable(events_remote.as_ref(), cx))
                        .log_err();
                }),
            };
            cx.notify();
            true
        });
        if !matches!(connected, Ok(true)) {
            log::debug!("stopped following a Host that's no longer needed");
        }
    }

    fn unreachable(&mut self, remote: Option<&RemoteConnectionOptions>, cx: &mut Context<Self>) {
        let Some(host) = self.host_mut(remote) else {
            return;
        };
        let delay = host.retry_delay;
        host.retry_delay = (delay * 2).min(MAX_RETRY_DELAY);
        let retry_remote = remote.cloned();
        host.state = RemoteHostState::Unreachable {
            _retry: cx.spawn(async move |this, cx| {
                cx.background_executor().timer(delay).await;
                this.update(cx, |this, cx| {
                    if let Some(project) = this.open_project(retry_remote.as_ref(), cx) {
                        this.connect(retry_remote.as_ref(), &project, cx);
                    }
                })
                .log_err();
            }),
        };
        cx.notify();
    }

    fn handle_event(
        &mut self,
        remote: Option<&RemoteConnectionOptions>,
        event: HostThreadListEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            HostThreadListEvent::Changed(thread) => {
                self.apply(remote, thread, cx);
            }
            HostThreadListEvent::Removed {
                agent_id,
                session_id,
            } => self.remove(remote, &agent_id, &session_id, cx),
            HostThreadListEvent::Notice(notice) => {
                if let Some(host) = self.host_mut(remote)
                    && !host.notices.contains(&notice)
                {
                    host.notices.push(notice);
                    cx.notify();
                }
            }
            HostThreadListEvent::Closed => {}
        }
    }

    fn remember_host_id(
        &mut self,
        remote: &RemoteConnectionOptions,
        host_id: HostId,
        cx: &mut Context<Self>,
    ) {
        let remote = RemoteKey::of(Some(remote));
        if self.host_ids.get(&remote) == Some(&host_id) {
            return;
        }
        self.host_ids.insert(remote.clone(), host_id.clone());
        let db = self.db.clone();
        cx.background_spawn(async move { db.save_host_id(remote, host_id).await })
            .detach_and_log_err(cx);
        cx.notify();
    }

    /// Drops the row of a Thread deleted on the Host.
    fn remove(
        &mut self,
        remote: Option<&RemoteConnectionOptions>,
        agent_id: &AgentId,
        session_id: &acp::SessionId,
        cx: &mut Context<Self>,
    ) {
        let Some(store) = ThreadMetadataStore::try_global(cx) else {
            return;
        };
        let Some(thread_id) = store
            .read(cx)
            .entry_by_session(session_id)
            .filter(|row| &row.agent_id == agent_id && row.matches_remote_connection(remote))
            .map(|row| row.thread_id)
        else {
            return;
        };
        if !self.listed.contains_key(&thread_id) {
            return;
        }
        store.update(cx, |store, cx| store.delete(thread_id, cx));
        self.forget(thread_id, cx);
        cx.notify();
    }

    /// Replaces what Zed kept of the Host's Threads with its list. A list
    /// Zed couldn't read all of only adds and updates rows, since it doesn't
    /// show which Threads are gone.
    fn replace(
        &mut self,
        remote: Option<&RemoteConnectionOptions>,
        listed: HostThreads,
        cx: &mut Context<Self>,
    ) {
        let Some(store) = ThreadMetadataStore::try_global(cx) else {
            return;
        };
        let mut present = HashSet::default();
        for thread in listed.threads {
            if let Some(thread_id) = self.apply(remote, thread, cx) {
                present.insert(thread_id);
            }
        }
        if !listed.complete {
            return;
        }
        let gone = store
            .read(cx)
            .entries()
            .filter(|row| {
                self.listed.contains_key(&row.thread_id)
                    && !present.contains(&row.thread_id)
                    && row.matches_remote_connection(remote)
            })
            .map(|row| row.thread_id)
            .collect::<Vec<_>>();
        for thread_id in gone {
            store.update(cx, |store, cx| store.delete(thread_id, cx));
            self.forget(thread_id, cx);
        }
    }

    /// Keeps a Thread the Host listed as a sidebar row, with its status.
    fn apply(
        &mut self,
        remote: Option<&RemoteConnectionOptions>,
        thread: ListedThread,
        cx: &mut Context<Self>,
    ) -> Option<ThreadId> {
        let store = ThreadMetadataStore::try_global(cx)?;
        let agent_id = AgentId::new(thread.meta.zed.agent.clone());
        let existing = store
            .read(cx)
            .entry_by_session(&thread.session_id)
            .filter(|row| row.agent_id == agent_id && row.matches_remote_connection(remote))
            .cloned();
        let thread_id = existing
            .as_ref()
            .map(|row| row.thread_id)
            .or_else(|| {
                thread
                    .meta
                    .zed
                    .thread_id
                    .as_deref()
                    .and_then(ThreadId::from_key_string)
            })
            .unwrap_or_else(ThreadId::new);
        let folders = std::iter::once(thread.cwd.clone())
            .chain(thread.additional_directories.iter().cloned())
            .collect::<Vec<_>>();
        let mut host_paths = WorktreePaths::from_folder_paths(&PathList::new(&[] as &[PathBuf]));
        for folder in &folders {
            let main_checkout = thread.meta.zed.main_checkouts.get(folder).unwrap_or(folder);
            host_paths.add_path(main_checkout, folder);
        }
        // A row this Zed app saved knows more, such as delta clones, unless
        // the Host knows a main checkout it doesn't.
        let worktree_paths = match &existing {
            Some(row)
                if row.worktree_paths.folder_path_list() == host_paths.folder_path_list()
                    && (thread.meta.zed.main_checkouts.is_empty()
                        || row.worktree_paths.main_worktree_path_list()
                            == host_paths.main_worktree_path_list()) =>
            {
                row.worktree_paths.clone()
            }
            _ => host_paths,
        };
        let row = ThreadMetadata {
            thread_id,
            session_id: Some(thread.session_id.clone()),
            agent_id,
            title: thread
                .title
                .clone()
                .map(SharedString::from)
                .or_else(|| existing.as_ref().and_then(|row| row.title.clone())),
            title_override: existing.as_ref().and_then(|row| row.title_override.clone()),
            updated_at: parse_time(thread.updated_at.as_deref())
                .or_else(|| existing.as_ref().map(|row| row.updated_at))
                .unwrap_or_else(Utc::now),
            created_at: parse_time(thread.meta.zed.created_at.as_deref())
                .or_else(|| existing.as_ref().and_then(|row| row.created_at)),
            interacted_at: parse_time(thread.meta.zed.interacted_at.as_deref())
                .or_else(|| existing.as_ref().and_then(|row| row.interacted_at)),
            worktree_paths,
            remote_connection: existing
                .as_ref()
                .map(|row| row.remote_connection.clone())
                .unwrap_or_else(|| remote.cloned()),
            archived: thread.archived,
        };
        if existing.as_ref() != Some(&row) {
            store.update(cx, |store, cx| store.save(row.clone(), cx));
        }

        let status = SavedStatus {
            status: thread.meta.zed.status,
            resets_at: thread.meta.zed.resets_at,
            reset_time_unknown: thread.meta.zed.reset_time_unknown,
        };
        let previous = self.listed.insert(thread_id, status.clone());
        if previous.as_ref() != Some(&status) {
            let db = self.db.clone();
            let saved = status.clone();
            cx.background_spawn(async move { db.save(thread_id, &saved).await })
                .detach_and_log_err(cx);
            let was_waiting =
                previous.is_some_and(|previous| previous.status == HostThreadStatus::WaitingForYou);
            match status.status {
                HostThreadStatus::WaitingForYou if !was_waiting => self.notify_waiting(&row, cx),
                HostThreadStatus::WaitingForYou => {}
                _ => self.dismiss_notification(thread_id, cx),
            }
            cx.notify();
        }
        Some(thread_id)
    }

    /// Keeps a listed Thread's status under another id: a view that created
    /// the Thread saved it under its own after the Host listed it.
    pub(crate) fn move_thread(&mut self, from: ThreadId, to: ThreadId, cx: &mut Context<Self>) {
        let Some(status) = self.listed.get(&from).cloned() else {
            return;
        };
        self.forget(from, cx);
        self.listed.insert(to, status.clone());
        let db = self.db.clone();
        cx.background_spawn(async move { db.save(to, &status).await })
            .detach_and_log_err(cx);
        cx.notify();
    }

    fn forget(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        if self.listed.remove(&thread_id).is_some() {
            let db = self.db.clone();
            cx.background_spawn(async move { db.delete(thread_id).await })
                .detach_and_log_err(cx);
        }
        self.dismiss_notification(thread_id, cx);
    }

    /// Raises Zed's "Thread needs you" notification for a listed Thread
    /// that waits for an answer. A Thread open in a window raises its own.
    fn notify_waiting(&mut self, thread: &ThreadMetadata, cx: &mut Context<Self>) {
        if AgentSettings::get_global(cx).notify_when_agent_waiting == NotifyWhenAgentWaiting::Never
        {
            return;
        }
        let Some(session_id) = thread.session_id.clone() else {
            return;
        };
        if is_open_in_a_window(&session_id, cx) {
            return;
        }
        let tag = NotificationTag::new(format!(
            "agent-host-thread-{}",
            thread.thread_id.to_key_string()
        ));
        let workspace = open_workspaces(cx).into_iter().find(|workspace| {
            same_remote(
                workspace
                    .read(cx)
                    .project()
                    .read(cx)
                    .remote_connection_options(cx),
                thread.remote_connection.as_ref(),
            )
        });
        let project_name = thread
            .folder_paths()
            .paths()
            .first()
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned());
        let caption = "Waiting for you";
        let body: SharedString = match project_name {
            Some(project_name) => format!("{caption} · {project_name}").into(),
            None => caption.into(),
        };
        let title = thread.title().unwrap_or_else(|| thread.agent_id.0.clone());
        let agent = Agent::from(thread.agent_id.clone());
        let thread_id = thread.thread_id;
        let work_dirs = Some(thread.folder_paths().clone());
        let thread_title = thread.title();
        let this = cx.weak_entity();
        system_notifications::show(cx, tag.clone(), title, body, move |cx| {
            this.update(cx, |this, _| this.notifications.remove(&thread_id))
                .log_err();
            if let Some(workspace) = workspace {
                open_thread(workspace, agent, thread_id, work_dirs, thread_title, cx);
            }
        });
        self.notifications.insert(thread_id, tag);
    }

    fn dismiss_notification(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        if let Some(tag) = self.notifications.remove(&thread_id) {
            system_notifications::dismiss(cx, &tag);
        }
    }
}

/// A remote's key in what Zed saves: its connection settings, empty for this
/// computer.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RemoteKey(String);

impl RemoteKey {
    pub fn of(remote: Option<&RemoteConnectionOptions>) -> Self {
        Self(
            remote
                .map(RemoteConnectionOptions::host_key)
                .unwrap_or_default(),
        )
    }
}

fn same_remote(
    first: Option<&RemoteConnectionOptions>,
    second: Option<&RemoteConnectionOptions>,
) -> bool {
    first.map(RemoteConnectionOptions::identity) == second.map(RemoteConnectionOptions::identity)
}

fn parse_time(time: Option<&str>) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(time?)
        .map(|time| time.with_timezone(&Utc))
        .log_err()
}

fn open_workspaces(cx: &App) -> Vec<Entity<Workspace>> {
    cx.windows()
        .into_iter()
        .filter_map(|window| window.downcast::<MultiWorkspace>())
        .filter_map(|window| window.read(cx).ok())
        .flat_map(|multi_workspace| multi_workspace.workspaces().cloned().collect::<Vec<_>>())
        .collect()
}

fn is_open_in_a_window(session_id: &acp::SessionId, cx: &App) -> bool {
    open_workspaces(cx).iter().any(|workspace| {
        workspace
            .read(cx)
            .panel::<AgentPanel>(cx)
            .is_some_and(|panel| {
                panel
                    .read(cx)
                    .conversation_views()
                    .iter()
                    .any(|view| view.read(cx).root_session_id.as_ref() == Some(session_id))
            })
    })
}

fn open_thread(
    workspace: Entity<Workspace>,
    agent: Agent,
    thread_id: ThreadId,
    work_dirs: Option<PathList>,
    title: Option<SharedString>,
    cx: &mut App,
) {
    let Some(window) = cx.windows().into_iter().find_map(|window| {
        let window = window.downcast::<MultiWorkspace>()?;
        window
            .read(cx)
            .ok()?
            .workspaces()
            .any(|candidate| candidate == &workspace)
            .then_some(window)
    }) else {
        return;
    };
    cx.activate(true);
    window
        .update(cx, |multi_workspace, window, cx| {
            window.activate_window();
            multi_workspace.activate(workspace.clone(), None, window, cx);
            workspace.update(cx, |workspace, cx| {
                workspace.reveal_panel::<AgentPanel>(window, cx);
                if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                    panel.update(cx, |panel, cx| {
                        panel.load_agent_thread(
                            agent, thread_id, work_dirs, title, true, window, cx,
                        );
                    });
                }
                workspace.focus_panel::<AgentPanel>(window, cx);
            });
        })
        .log_err();
}

/// The last known status of each Thread listed from a Host, so Threads keep
/// their status while their Host is unreachable, also after Zed restarts.
struct HostThreadListDb(ThreadSafeConnection);

impl Domain for HostThreadListDb {
    const NAME: &str = stringify!(HostThreadListDb);

    const MIGRATIONS: &[&str] = &[
        sql!(
            CREATE TABLE host_listed_threads(
                thread_id BLOB PRIMARY KEY,
                status TEXT NOT NULL
            ) STRICT;
        ),
        sql!(
            CREATE TABLE host_ids(
                remote TEXT PRIMARY KEY,
                host_id TEXT NOT NULL
            ) STRICT;
            CREATE TABLE host_launched_directly(
                remote TEXT NOT NULL,
                agent_id TEXT NOT NULL,
                PRIMARY KEY(remote, agent_id)
            ) STRICT;
        ),
    ];
}

db::static_connection!(HostThreadListDb, []);

impl HostThreadListDb {
    fn list(&self) -> Result<Vec<(ThreadId, SavedStatus)>> {
        let rows = self
            .select::<(ThreadId, String)>("SELECT thread_id, status FROM host_listed_threads")?(
        )?;
        Ok(rows
            .into_iter()
            .filter_map(|(thread_id, status)| {
                Some((thread_id, serde_json::from_str(&status).log_err()?))
            })
            .collect())
    }

    fn host_ids(&self) -> Result<Vec<(RemoteKey, HostId)>> {
        let rows = self.select::<(String, String)>("SELECT remote, host_id FROM host_ids")?()?;
        Ok(rows
            .into_iter()
            .map(|(remote, host_id)| (RemoteKey(remote), HostId::new(host_id)))
            .collect())
    }

    async fn save_host_id(&self, remote: RemoteKey, host_id: HostId) -> Result<()> {
        self.write(move |connection| {
            connection.exec_bound::<(String, String)>(
                "INSERT INTO host_ids(remote, host_id) VALUES (?1, ?2) \
                 ON CONFLICT(remote) DO UPDATE SET host_id = excluded.host_id",
            )?((remote.0, host_id.as_str().to_owned()))
        })
        .await
    }

    fn launched_directly(&self) -> Result<Vec<(RemoteKey, AgentId)>> {
        let rows = self
            .select::<(String, String)>("SELECT remote, agent_id FROM host_launched_directly")?(
        )?;
        Ok(rows
            .into_iter()
            .map(|(remote, agent_id)| (RemoteKey(remote), AgentId::new(agent_id)))
            .collect())
    }

    async fn save_launched_directly(&self, remote: RemoteKey, agent_id: AgentId) -> Result<()> {
        self.write(move |connection| {
            connection.exec_bound::<(String, String)>(
                "INSERT OR IGNORE INTO host_launched_directly(remote, agent_id) VALUES (?1, ?2)",
            )?((remote.0, agent_id.0.to_string()))
        })
        .await
    }

    async fn forget_launched_directly(&self, remote: RemoteKey, agent_id: AgentId) -> Result<()> {
        self.write(move |connection| {
            connection.exec_bound::<(String, String)>(
                "DELETE FROM host_launched_directly WHERE remote = ?1 AND agent_id = ?2",
            )?((remote.0, agent_id.0.to_string()))
        })
        .await
    }

    async fn save(&self, thread_id: ThreadId, status: &SavedStatus) -> Result<()> {
        let status = serde_json::to_string(status)?;
        self.write(move |connection| {
            let mut statement = Statement::prepare(
                connection,
                "INSERT INTO host_listed_threads(thread_id, status) VALUES (?1, ?2) \
                 ON CONFLICT(thread_id) DO UPDATE SET status = excluded.status",
            )?;
            let next = statement.bind(&thread_id, 1)?;
            statement.bind(&status, next)?;
            statement.exec()
        })
        .await
    }

    async fn delete(&self, thread_id: ThreadId) -> Result<()> {
        self.write(move |connection| {
            let mut statement = Statement::prepare(
                connection,
                "DELETE FROM host_listed_threads WHERE thread_id = ?",
            )?;
            statement.bind(&thread_id, 1)?;
            statement.exec()
        })
        .await
    }
}
