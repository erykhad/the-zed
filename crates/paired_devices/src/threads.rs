//! The Threads a Paired Device can reach: every non-archived Thread Zed knows, whether or not
//! its Project has a window, with its status, and loading one so that a device can watch it.

use std::{path::Path, rc::Rc};

use acp_thread::{AcpThread, AcpThreadEvent};
use agent_client_protocol::{Error as RpcError, ErrorCode, v1::schema as acp};
use agent_servers::AgentServer;
use agent_ui::{
    Agent, AgentConnectionStore, HostThreads, ThreadId,
    thread_metadata_store::{ThreadMetadata, ThreadMetadataStore},
};
use anyhow::{Result, anyhow};
use collections::{HashMap, HashSet};
use futures::{FutureExt as _, future::Shared};
use gpui::{
    App, AsyncApp, Context, Entity, EntityId, EventEmitter, SharedString, Subscription, Task,
    WeakEntity,
};
use project::{LocalProjectFlags, Project};
use remote::{ConnectionState, RemoteClient, RemoteConnectionIdentity, RemoteConnectionOptions};
use remote_connection::InteractiveAuthRequired;
use serde::{Deserialize, Serialize};
use serde_json::json;
use util::ResultExt as _;
use workspace::AppState;

use crate::{
    acp_endpoint::{KnownProject, UnavailableProject, UnavailableReason},
    projects::{ProjectLocation, RecentProjectsSource, known_projects, recent_projects_from_db},
    sibling_threads,
};

/// The JSON-RPC error code for requests about a remote Project that the Host can't reach without
/// the user.
pub const REMOTE_PROJECT_UNAVAILABLE: ErrorCode = ErrorCode::new(-32050);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadStatus {
    Running,
    WaitingForPermission,
    Idle,
    Failed,
}

impl ThreadStatus {
    /// Mirrors the order the threads sidebar uses: a prompt waiting for an answer matters most.
    pub(crate) fn of(thread: &AcpThread) -> Self {
        if thread.is_waiting_for_confirmation() {
            Self::WaitingForPermission
        } else if thread.had_error() {
            Self::Failed
        } else if thread.status() != acp_thread::ThreadStatus::Idle {
            Self::Running
        } else {
            Self::Idle
        }
    }
}

/// Builds the agent server for an agent. Tests replace it to run scripted agents.
pub(crate) type AgentServerFactory = Rc<dyn Fn(&Agent, &mut App) -> Result<Rc<dyn AgentServer>>>;

/// Connects to a remote host without a window. Tests replace it, since they can't run SSH.
pub(crate) type RemoteConnector =
    Rc<dyn Fn(RemoteConnectionOptions, &mut App) -> Task<Result<Option<Entity<RemoteClient>>>>>;

pub(crate) enum ThreadDirectoryEvent {
    StatusChanged {
        thread_id: ThreadId,
        status: ThreadStatus,
    },
}

#[derive(Clone, Debug)]
pub(crate) enum OpenThreadError {
    NotFound,
    UnknownProject,
    UnknownAgent(String),
    NoDefaultAgent,
    RemoteProjectUnavailable {
        host: String,
        reason: UnavailableReason,
    },
    Failed(SharedString),
}

impl OpenThreadError {
    fn failed(error: impl std::fmt::Display) -> Self {
        Self::Failed(error.to_string().into())
    }

    pub(crate) fn to_rpc_error(&self) -> RpcError {
        match self {
            Self::NotFound => RpcError::new(
                ErrorCode::RESOURCE_NOT_FOUND,
                "There's no Thread with this session ID on this computer.",
            ),
            Self::UnknownProject => RpcError::new(
                ErrorCode::RESOURCE_NOT_FOUND,
                "There's no such Project on this computer. Pick one from _zed/projects.",
            ),
            Self::UnknownAgent(agent) => RpcError::new(
                ErrorCode::INVALID_PARAMS,
                format!("There's no agent {agent:?} on this computer. Pick one from _zed/agents."),
            ),
            Self::NoDefaultAgent => RpcError::new(
                ErrorCode::INVALID_PARAMS,
                "This computer has no agent to start a Thread with by default. Pick one from _zed/agents.",
            ),
            Self::RemoteProjectUnavailable { host, reason } => RpcError::new(
                REMOTE_PROJECT_UNAVAILABLE,
                unavailable_message(host, *reason),
            )
            .data(json!({ "host": host, "reason": reason })),
            Self::Failed(message) => RpcError::new(ErrorCode::INTERNAL_ERROR, message.to_string()),
        }
    }
}

/// A Thread loaded on the Host, with the connection store that keeps its agent running until
/// someone holds the Thread.
#[derive(Clone)]
pub(crate) struct OpenedThread {
    pub agent: Agent,
    pub thread: Entity<AcpThread>,
    pub connection_store: Entity<AgentConnectionStore>,
}

type OpenThreadTask = Shared<Task<Result<OpenedThread, OpenThreadError>>>;

/// A Thread a Paired Device started.
#[derive(Clone)]
pub(crate) struct StartedThread {
    pub thread_id: ThreadId,
    pub opened: OpenedThread,
}

/// Knows every Thread a Paired Device can list, and the status of the ones loaded on the Host.
pub(crate) struct ThreadDirectory {
    live_threads: Vec<LiveThread>,
    opening: HashMap<ThreadId, OpenThreadTask>,
    agent_servers: AgentServerFactory,
    remote_connector: RemoteConnector,
    recent_projects: RecentProjectsSource,
    /// Remote computers that asked for a password or passphrase the last time the Host
    /// connected to them without a window.
    needs_authentication: HashSet<RemoteConnectionIdentity<'static>>,
    _new_threads: Subscription,
    _window_closed: Subscription,
}

struct LiveThread {
    entity_id: EntityId,
    thread: WeakEntity<AcpThread>,
    status: ThreadStatus,
    /// Set for Threads the Host started. No agent panel saves their metadata, so the Host does.
    started_as: Option<ThreadId>,
    _subscriptions: [Subscription; 2],
}

impl EventEmitter<ThreadDirectoryEvent> for ThreadDirectory {}

impl ThreadDirectory {
    pub(crate) fn new(cx: &mut Context<Self>) -> Self {
        let agent_servers: AgentServerFactory = Rc::new(|agent, cx| {
            let fs = AppState::try_global(cx)
                .ok_or_else(|| anyhow!("Zed hasn't finished starting"))?
                .fs
                .clone();
            let thread_store = agent::ThreadStore::try_global(cx)
                .ok_or_else(|| anyhow!("Zed's agent isn't ready"))?;
            Ok(agent.server(fs, thread_store))
        });
        let remote_connector: RemoteConnector = Rc::new(remote_connection::connect_without_prompts);
        Self::with_dependencies(agent_servers, remote_connector, cx)
    }

    pub(crate) fn with_dependencies(
        agent_servers: AgentServerFactory,
        remote_connector: RemoteConnector,
        cx: &mut Context<Self>,
    ) -> Self {
        let recent_projects = recent_projects_from_db();
        let this = cx.weak_entity();
        let new_threads = cx.observe_new(move |_: &mut AcpThread, _, cx| {
            let thread = cx.entity();
            let this = this.clone();
            // The Thread is still being created, and whoever creates it may be updating other
            // entities, so start tracking it once that's done.
            cx.defer(move |cx| {
                this.update(cx, |this, cx| this.track(thread, cx)).ok();
            });
        });
        let this = cx.weak_entity();
        let window_closed = cx.on_window_closed(move |cx, _| {
            let this = this.clone();
            // Once the window's workspace is released, and its agent panel has handed its
            // running Threads to the Host.
            cx.defer(move |cx| {
                this.update(cx, |this, cx| {
                    this.start_sibling_threads_without_windows(cx)
                })
                .ok();
            });
        });
        Self {
            live_threads: Vec::new(),
            opening: HashMap::default(),
            agent_servers,
            remote_connector,
            recent_projects,
            needs_authentication: HashSet::default(),
            _new_threads: new_threads,
            _window_closed: window_closed,
        }
    }

    /// Makes the Host start the sibling Threads of Zed's agent in every held Project that no
    /// window shows. A Project whose window closed still has its agent panel's handler, which
    /// fails for want of the window.
    fn start_sibling_threads_without_windows(&self, cx: &mut Context<Self>) {
        let Some(host_threads) = HostThreads::try_global(cx) else {
            return;
        };
        let window_projects = window_projects(cx);
        let host_threads = host_threads.read(cx);
        let held_threads = host_threads
            .held_projects()
            .filter(|project| !window_projects.contains(project))
            .flat_map(|project| {
                host_threads
                    .held_threads_in(project)
                    .into_iter()
                    .filter_map(|(thread_id, _)| host_threads.held_thread(thread_id).cloned())
                    .map(|thread| (project.downgrade(), thread))
            })
            .collect::<Vec<_>>();
        let this = cx.weak_entity();
        for (project, thread) in held_threads {
            let connection = thread.read(cx).connection().clone();
            sibling_threads::install(&connection, this.clone(), project, cx);
        }
    }

    #[cfg(test)]
    pub(crate) fn set_agent_servers(&mut self, agent_servers: AgentServerFactory) {
        self.agent_servers = agent_servers;
    }

    #[cfg(test)]
    pub(crate) fn set_remote_connector(&mut self, remote_connector: RemoteConnector) {
        self.remote_connector = remote_connector;
    }

    #[cfg(test)]
    pub(crate) fn set_recent_projects(&mut self, recent_projects: RecentProjectsSource) {
        self.recent_projects = recent_projects;
    }

    fn track(&mut self, thread: Entity<AcpThread>, cx: &mut Context<Self>) {
        // Subagents' Threads are part of their parent's.
        if thread.read(cx).parent_session_id().is_some() {
            return;
        }
        let entity_id = thread.entity_id();
        if self
            .live_threads
            .iter()
            .any(|live| live.entity_id == entity_id)
        {
            return;
        }
        let status = ThreadStatus::of(thread.read(cx));
        let subscriptions = [
            cx.subscribe(&thread, move |this, thread, event: &AcpThreadEvent, cx| {
                if affects_metadata(event) {
                    this.save_started_thread(entity_id, &thread, cx);
                }
                this.update_status(entity_id, &thread, cx);
            }),
            cx.observe_release(&thread, move |this, thread, cx| {
                this.thread_released(entity_id, thread, cx);
            }),
        ];
        self.live_threads.push(LiveThread {
            entity_id,
            thread: thread.downgrade(),
            status,
            started_as: None,
            _subscriptions: subscriptions,
        });
        if status != ThreadStatus::Idle {
            let thread_id = thread_id_of(thread.read(cx), cx);
            emit_status(thread_id, status, cx);
        }
    }

    fn save_started_thread(
        &self,
        entity_id: EntityId,
        thread: &Entity<AcpThread>,
        cx: &mut Context<Self>,
    ) {
        let Some(thread_id) = self
            .live_threads
            .iter()
            .find(|live| live.entity_id == entity_id)
            .and_then(|live| live.started_as)
        else {
            return;
        };
        if let Some(store) = metadata_store(cx) {
            store.update(cx, |store, cx| store.save_thread(thread_id, thread, cx));
        }
    }

    fn update_status(
        &mut self,
        entity_id: EntityId,
        thread: &Entity<AcpThread>,
        cx: &mut Context<Self>,
    ) {
        let status = ThreadStatus::of(thread.read(cx));
        let Some(live) = self
            .live_threads
            .iter_mut()
            .find(|live| live.entity_id == entity_id)
        else {
            return;
        };
        if live.status != status {
            live.status = status;
            let thread_id = live
                .started_as
                .or_else(|| thread_id_of(thread.read(cx), cx));
            emit_status(thread_id, status, cx);
        }
    }

    fn thread_released(&mut self, entity_id: EntityId, thread: &AcpThread, cx: &mut Context<Self>) {
        let Some(index) = self
            .live_threads
            .iter()
            .position(|live| live.entity_id == entity_id)
        else {
            return;
        };
        let live = self.live_threads.remove(index);
        // A Thread that isn't loaded anywhere is idle, unless another copy of it is still loaded.
        if live.status != ThreadStatus::Idle && self.live_thread_for_session(thread, cx).is_none() {
            emit_status(thread_id_of(thread, cx), ThreadStatus::Idle, cx);
        }
    }

    fn live_thread_for_session(&self, thread: &AcpThread, cx: &App) -> Option<Entity<AcpThread>> {
        let agent_id = thread.connection().agent_id();
        self.live_threads
            .iter()
            .filter_map(|live| live.thread.upgrade())
            .find(|candidate| {
                let candidate = candidate.read(cx);
                candidate.session_id() == thread.session_id()
                    && candidate.connection().agent_id() == agent_id
            })
    }

    /// The loaded Thread for `metadata`, preferring the one the Host holds.
    fn live_thread(&self, metadata: &ThreadMetadata, cx: &App) -> Option<Entity<AcpThread>> {
        if let Some(thread) = HostThreads::try_global(cx).and_then(|host_threads| {
            host_threads
                .read(cx)
                .held_thread(metadata.thread_id)
                .cloned()
        }) {
            return Some(thread);
        }
        let session_id = metadata.session_id.as_ref()?;
        self.live_threads
            .iter()
            .filter_map(|live| live.thread.upgrade())
            .find(|thread| {
                let thread = thread.read(cx);
                thread.session_id() == session_id
                    && thread.connection().agent_id() == metadata.agent_id
            })
    }

    pub(crate) fn status(&self, metadata: &ThreadMetadata, cx: &App) -> ThreadStatus {
        self.live_thread(metadata, cx)
            .map_or(ThreadStatus::Idle, |thread| {
                ThreadStatus::of(thread.read(cx))
            })
    }

    pub(crate) fn live_thread_by_id(
        &self,
        thread_id: ThreadId,
        cx: &App,
    ) -> Option<Entity<AcpThread>> {
        let metadata = metadata_store(cx)?.read(cx).entry(thread_id)?.clone();
        self.live_thread(&metadata, cx)
    }

    /// Every non-archived Thread, most recently updated first. With `cwd`, only the Threads
    /// whose Project includes that folder.
    pub(crate) fn list_sessions(&self, cwd: Option<&Path>, cx: &App) -> Vec<acp::SessionInfo> {
        let Some(store) = metadata_store(cx) else {
            return Vec::new();
        };
        let mut threads = store
            .read(cx)
            .entries()
            .filter(|metadata| !metadata.archived && !metadata.is_draft())
            .filter(|metadata| cwd.is_none_or(|cwd| metadata.references_folder_path(cwd)))
            .collect::<Vec<_>>();
        threads.sort_by_key(|metadata| std::cmp::Reverse(metadata.updated_at));
        threads
            .into_iter()
            .filter_map(|metadata| self.session_info(metadata, cx))
            .collect()
    }

    fn session_info(&self, metadata: &ThreadMetadata, cx: &App) -> Option<acp::SessionInfo> {
        let mut paths = metadata.folder_paths().ordered_paths().cloned();
        let cwd = paths.next()?;
        let mut meta = acp::Meta::new();
        meta.insert(
            "zed".into(),
            json!({
                "agent": metadata.agent_id.0.as_ref(),
                "status": self.status(metadata, cx),
                "project": self.project_json(metadata, cx),
            }),
        );
        Some(
            acp::SessionInfo::new(session_id(metadata.thread_id), cwd)
                .additional_directories(paths.collect())
                .title(metadata.display_title().to_string())
                .updated_at(metadata.updated_at.to_rfc3339())
                .meta(meta),
        )
    }

    /// The Thread's Project, as `_meta.zed.project` of a listed session.
    fn project_json(&self, metadata: &ThreadMetadata, cx: &App) -> serde_json::Value {
        let location = ProjectLocation::of_thread(metadata);
        let mut project = json!({
            "id": location.id(),
            "paths": location.ordered_paths(),
            "remote": location.remote_host(),
        });
        if let Some(unavailable) = self.unavailable_project(&location, cx) {
            project["unavailable"] = json!(unavailable);
        }
        project
    }

    /// Why the remote Project at `location` can't be used now, if it can't.
    fn unavailable(&self, location: &ProjectLocation, cx: &App) -> Option<UnavailableReason> {
        let options = location.remote.as_ref()?;
        if let Some(found) = find_project(location, cx) {
            let remote_client = found.project.read(cx).remote_client()?;
            return match remote_client.read(cx).connection_state() {
                ConnectionState::Connected | ConnectionState::HeartbeatMissed => None,
                ConnectionState::Connecting | ConnectionState::Reconnecting => {
                    Some(UnavailableReason::Reconnecting)
                }
                ConnectionState::Disconnected => Some(UnavailableReason::Disconnected),
            };
        }
        self.needs_authentication
            .contains(&options.identity())
            .then_some(UnavailableReason::NeedsAuthentication)
    }

    fn unavailable_project(
        &self,
        location: &ProjectLocation,
        cx: &App,
    ) -> Option<UnavailableProject> {
        let reason = self.unavailable(location, cx)?;
        let host = location.remote.as_ref()?.display_name();
        Some(UnavailableProject {
            reason,
            message: unavailable_message(&host, reason),
        })
    }

    pub(crate) fn thread_id(&self, session_id: &acp::SessionId, cx: &App) -> Option<ThreadId> {
        metadata_store(cx)?
            .read(cx)
            .entries()
            .find(|metadata| metadata.thread_id.to_key_string() == session_id.0.as_ref())
            .map(|metadata| metadata.thread_id)
    }

    /// Loads a saved Thread, opening its Project without a window if no window shows it, or
    /// returns the Thread if it's already loaded. Concurrent calls share one load.
    pub(crate) fn open_thread(
        &mut self,
        thread_id: ThreadId,
        cx: &mut Context<Self>,
    ) -> OpenThreadTask {
        if let Some(task) = self.opening.get(&thread_id) {
            return task.clone();
        }
        let open = self.load_thread(thread_id, cx);
        let task = cx
            .spawn(async move |this, cx| {
                let result = open.await;
                this.update(cx, |this, _| this.opening.remove(&thread_id))
                    .ok();
                result
            })
            .shared();
        self.opening.insert(thread_id, task.clone());
        task
    }

    fn load_thread(
        &mut self,
        thread_id: ThreadId,
        cx: &mut Context<Self>,
    ) -> Task<Result<OpenedThread, OpenThreadError>> {
        let Some(metadata) = metadata_store(cx)
            .and_then(|store| store.read(cx).entry(thread_id).cloned())
            .filter(|metadata| !metadata.is_draft())
        else {
            return Task::ready(Err(OpenThreadError::NotFound));
        };
        let agent = Agent::from(metadata.agent_id.clone());

        if let Some(thread) = self.live_thread(&metadata, cx) {
            let project = thread.read(cx).project().clone();
            let connection_store = HostThreads::global(cx).update(cx, |host_threads, cx| {
                host_threads.connection_store(&project, cx)
            });
            return Task::ready(Ok(OpenedThread {
                agent,
                thread,
                connection_store,
            }));
        }

        let location = ProjectLocation::of_thread(&metadata);
        let connect = self.connect(&location, agent.clone(), cx);
        cx.spawn(async move |_, cx| {
            let Connected {
                project,
                connection_store,
                connection,
            } = connect.await?;
            let load = cx.update(|cx| load_session(connection, &metadata, project, cx));
            let thread = load.await.map_err(|error| {
                OpenThreadError::failed(format!("Couldn't load the Thread: {error:#}"))
            })?;
            Ok(OpenedThread {
                agent,
                thread,
                connection_store,
            })
        })
    }

    /// Every Project a device can start a Thread in, as `_zed/projects` lists them.
    pub(crate) fn known_projects(
        &self,
        cx: &mut Context<Self>,
    ) -> Task<Vec<(ProjectLocation, KnownProject)>> {
        let recent = (self.recent_projects)(cx);
        cx.spawn(async move |this, cx| {
            let recent = recent.await.log_err().unwrap_or_default();
            this.read_with(cx, |this, cx| {
                let mut projects = match metadata_store(cx) {
                    Some(store) => {
                        let threads = store
                            .read(cx)
                            .entries()
                            .filter(|metadata| !metadata.archived && !metadata.is_draft())
                            .collect::<Vec<_>>();
                        known_projects(recent, &threads)
                    }
                    None => known_projects(recent, &[]),
                };
                for (location, project) in &mut projects {
                    project.unavailable = this.unavailable_project(location, cx);
                }
                projects
            })
            .unwrap_or_default()
        })
    }

    /// Starts a Thread with `agent` in the Project at `location`, opening the Project without a
    /// window if no window shows it.
    pub(crate) fn start_thread(
        &mut self,
        location: ProjectLocation,
        agent: Agent,
        cx: &mut Context<Self>,
    ) -> Task<Result<StartedThread, OpenThreadError>> {
        let connect = self.connect(&location, agent.clone(), cx);
        cx.spawn(async move |this, cx| {
            let Connected {
                project,
                connection_store,
                connection,
            } = connect.await?;
            let new_session =
                cx.update(|cx| connection.new_session(project, location.paths.clone(), cx));
            let thread = new_session.await.map_err(|error| {
                OpenThreadError::failed(format!("The agent couldn't start a Thread: {error:#}"))
            })?;
            let thread_id = ThreadId::new();
            this.update(cx, |this, cx| {
                this.track(thread.clone(), cx);
                if let Some(live) = this
                    .live_threads
                    .iter_mut()
                    .find(|live| live.entity_id == thread.entity_id())
                {
                    live.started_as = Some(thread_id);
                }
                this.save_started_thread(thread.entity_id(), &thread, cx);
            })
            .map_err(OpenThreadError::failed)?;
            Ok(StartedThread {
                thread_id,
                opened: OpenedThread {
                    agent,
                    thread,
                    connection_store,
                },
            })
        })
    }

    /// Connects to `agent` in the Project at `location`, through the store the Project's agent
    /// panel uses too.
    fn connect(
        &mut self,
        location: &ProjectLocation,
        agent: Agent,
        cx: &mut Context<Self>,
    ) -> Task<Result<Connected, OpenThreadError>> {
        let server = match (self.agent_servers)(&agent, cx) {
            Ok(server) => server,
            Err(error) => return Task::ready(Err(OpenThreadError::failed(error))),
        };
        let (project, has_window) = match find_project(location, cx) {
            Some(found) => {
                if let Some(reason) = self.unavailable(location, cx) {
                    let host = location
                        .remote
                        .as_ref()
                        .map(|options| options.display_name())
                        .unwrap_or_default();
                    return Task::ready(Err(OpenThreadError::RemoteProjectUnavailable {
                        host,
                        reason,
                    }));
                }
                (Task::ready(Ok(found.project)), found.has_window)
            }
            None => (self.open_project_without_window(location, cx), false),
        };

        cx.spawn(async move |this, cx| {
            let project = project.await?;
            let connection_store = cx.update(|cx| {
                HostThreads::global(cx).update(cx, |host_threads, cx| {
                    host_threads.connection_store(&project, cx)
                })
            });
            let connected = cx.update(|cx| {
                connection_store
                    .update(cx, |store, cx| {
                        store.request_connection(agent.clone(), server, cx)
                    })
                    .read(cx)
                    .wait_for_connection()
            });
            let connection = connected
                .await
                .map_err(|error| OpenThreadError::failed(format!("{error:?}")))?
                .connection;
            if !has_window {
                cx.update(|cx| {
                    sibling_threads::install(&connection, this.clone(), project.downgrade(), cx)
                });
            }
            Ok(Connected {
                project,
                connection_store,
                connection,
            })
        })
    }

    fn open_project_without_window(
        &self,
        location: &ProjectLocation,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Project>, OpenThreadError>> {
        let Some(app_state) = AppState::try_global(cx) else {
            return Task::ready(Err(OpenThreadError::failed(
                "Zed hasn't finished starting.",
            )));
        };
        let paths = location.ordered_paths();
        let Some(options) = location.remote.clone() else {
            let project = Project::local(
                app_state.client.clone(),
                app_state.node_runtime.clone(),
                app_state.languages.clone(),
                app_state.fs.clone(),
                None,
                LocalProjectFlags::default(),
                cx,
            );
            return cx.spawn(async move |_, cx| {
                add_worktrees(&project, &paths, cx).await?;
                Ok(project)
            });
        };

        let host = options.display_name();
        let identity = options.identity().into_owned();
        let connect = (self.remote_connector)(options, cx);
        cx.spawn(async move |this, cx| {
            let connected = connect.await;
            let needs_authentication = matches!(
                &connected,
                Err(error) if error.is::<InteractiveAuthRequired>()
            );
            this.update(cx, |this, _| {
                if needs_authentication {
                    this.needs_authentication.insert(identity);
                } else {
                    this.needs_authentication.remove(&identity);
                }
            })
            .ok();
            let remote_client = match connected {
                Ok(Some(remote_client)) => remote_client,
                Ok(None) => {
                    return Err(OpenThreadError::failed(format!(
                        "Connecting to {host} was cancelled."
                    )));
                }
                Err(_) if needs_authentication => {
                    return Err(OpenThreadError::RemoteProjectUnavailable {
                        host,
                        reason: UnavailableReason::NeedsAuthentication,
                    });
                }
                Err(error) => {
                    return Err(OpenThreadError::failed(format!(
                        "Couldn't connect to {host}: {error:#}"
                    )));
                }
            };
            let project = cx.update(|cx| {
                Project::remote(
                    remote_client,
                    app_state.client.clone(),
                    app_state.node_runtime.clone(),
                    app_state.languages.clone(),
                    app_state.fs.clone(),
                    true,
                    cx,
                )
            });
            add_worktrees(&project, &paths, cx).await?;
            Ok(project)
        })
    }
}

fn metadata_store(cx: &App) -> Option<Entity<ThreadMetadataStore>> {
    ThreadMetadataStore::try_global(cx)
}

/// A Thread's ACP session ID on the Paired Device API. It's the Thread's ID, because agents'
/// own session IDs are unique only per agent.
pub(crate) fn session_id(thread_id: ThreadId) -> acp::SessionId {
    acp::SessionId::new(thread_id.to_key_string())
}

fn emit_status(
    thread_id: Option<ThreadId>,
    status: ThreadStatus,
    cx: &mut Context<ThreadDirectory>,
) {
    if let Some(thread_id) = thread_id {
        cx.emit(ThreadDirectoryEvent::StatusChanged { thread_id, status });
    }
}

fn thread_id_of(thread: &AcpThread, cx: &App) -> Option<ThreadId> {
    let agent_id = thread.connection().agent_id();
    metadata_store(cx)?
        .read(cx)
        .entries()
        .find(|metadata| {
            metadata.session_id.as_ref() == Some(thread.session_id())
                && metadata.agent_id == agent_id
        })
        .map(|metadata| metadata.thread_id)
}

/// The Projects that windows show.
fn window_projects(cx: &App) -> Vec<Entity<Project>> {
    AppState::try_global(cx)
        .map(|app_state| {
            app_state
                .workspace_store
                .read(cx)
                .workspaces()
                .filter_map(|workspace| workspace.upgrade())
                .map(|workspace| workspace.read(cx).project().clone())
                .collect()
        })
        .unwrap_or_default()
}

/// A Project that a window shows, or that the Host holds, with exactly the folders at
/// `location`.
struct FoundProject {
    project: Entity<Project>,
    has_window: bool,
}

fn find_project(location: &ProjectLocation, cx: &App) -> Option<FoundProject> {
    let window_projects = window_projects(cx)
        .into_iter()
        .map(|project| (project, true));
    let held_projects = HostThreads::try_global(cx)
        .map(|host_threads| {
            host_threads
                .read(cx)
                .held_projects()
                .map(|project| (project.clone(), false))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    window_projects
        .chain(held_projects)
        .find(|(project, _)| ProjectLocation::of_project(project.read(cx), cx).same_as(location))
        .map(|(project, has_window)| FoundProject {
            project,
            has_window,
        })
}

fn unavailable_message(host: &str, reason: UnavailableReason) -> String {
    match reason {
        UnavailableReason::NeedsAuthentication => format!(
            "Zed can't reach {host} without a password or passphrase. Connect from the computer, then try again."
        ),
        UnavailableReason::Disconnected => format!(
            "Zed lost its connection to {host}. Reconnect from the computer, then try again."
        ),
        UnavailableReason::Reconnecting => {
            format!("Zed is reconnecting to {host}. Try again in a moment.")
        }
    }
}

/// The events after which the agent panel saves a Thread's metadata.
fn affects_metadata(event: &AcpThreadEvent) -> bool {
    matches!(
        event,
        AcpThreadEvent::NewEntry
            | AcpThreadEvent::TitleUpdated
            | AcpThreadEvent::ToolAuthorizationRequested(_)
            | AcpThreadEvent::ToolAuthorizationReceived(_)
            | AcpThreadEvent::ElicitationRequested(_)
            | AcpThreadEvent::ElicitationResponded(_)
            | AcpThreadEvent::Stopped { .. }
            | AcpThreadEvent::Error
            | AcpThreadEvent::ConnectionLost
            | AcpThreadEvent::LoadError(_)
            | AcpThreadEvent::Refusal
            | AcpThreadEvent::WorkingDirectoriesUpdated
    )
}

struct Connected {
    project: Entity<Project>,
    connection_store: Entity<AgentConnectionStore>,
    connection: Rc<dyn acp_thread::AgentConnection>,
}

async fn add_worktrees(
    project: &Entity<Project>,
    paths: &[std::path::PathBuf],
    cx: &mut AsyncApp,
) -> Result<(), OpenThreadError> {
    for path in paths {
        project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(path, true, cx)
            })
            .await
            .map_err(|error| {
                OpenThreadError::failed(format!("Couldn't open {}: {error:#}", path.display()))
            })?;
    }
    Ok(())
}

fn load_session(
    connection: Rc<dyn acp_thread::AgentConnection>,
    metadata: &ThreadMetadata,
    project: Entity<Project>,
    cx: &mut App,
) -> Task<Result<Entity<AcpThread>>> {
    let Some(session_id) = metadata.session_id.clone() else {
        return Task::ready(Err(anyhow!("the Thread has no session")));
    };
    let work_dirs = metadata.folder_paths().clone();
    let title = metadata.title();
    if connection.supports_load_session() {
        connection.load_session(session_id, project, work_dirs, title, cx)
    } else if connection.supports_resume_session() {
        connection.resume_session(session_id, project, work_dirs, title, cx)
    } else {
        Task::ready(Err(anyhow!("this agent can't load saved Threads")))
    }
}
