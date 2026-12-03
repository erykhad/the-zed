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
use collections::HashMap;
use futures::{FutureExt as _, future::Shared};
use gpui::{
    App, AsyncApp, Context, Entity, EntityId, EventEmitter, SharedString, Subscription, Task,
    WeakEntity,
};
use project::{LocalProjectFlags, Project};
use remote::{RemoteClient, RemoteConnectionOptions};
use remote_connection::InteractiveAuthRequired;
use serde::{Deserialize, Serialize};
use serde_json::json;
use util::path_list::PathList;
use workspace::AppState;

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
    RemoteProjectUnavailable { host: String },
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
            Self::RemoteProjectUnavailable { host } => RpcError::new(
                REMOTE_PROJECT_UNAVAILABLE,
                format!(
                    "Zed can't reach {host} without a password or passphrase. Connect from the computer, then try again."
                ),
            )
            .data(json!({ "host": host })),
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

/// Knows every Thread a Paired Device can list, and the status of the ones loaded on the Host.
pub(crate) struct ThreadDirectory {
    live_threads: Vec<LiveThread>,
    opening: HashMap<ThreadId, OpenThreadTask>,
    agent_servers: AgentServerFactory,
    remote_connector: RemoteConnector,
    _new_threads: Subscription,
}

struct LiveThread {
    entity_id: EntityId,
    thread: WeakEntity<AcpThread>,
    status: ThreadStatus,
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
        Self {
            live_threads: Vec::new(),
            opening: HashMap::default(),
            agent_servers,
            remote_connector,
            _new_threads: new_threads,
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

    fn track(&mut self, thread: Entity<AcpThread>, cx: &mut Context<Self>) {
        // Subagents' Threads are part of their parent's.
        if thread.read(cx).parent_session_id().is_some() {
            return;
        }
        let entity_id = thread.entity_id();
        let status = ThreadStatus::of(thread.read(cx));
        let subscriptions = [
            cx.subscribe(&thread, move |this, thread, _: &AcpThreadEvent, cx| {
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
            _subscriptions: subscriptions,
        });
        if status != ThreadStatus::Idle {
            let thread_id = thread_id_of(thread.read(cx), cx);
            emit_status(thread_id, status, cx);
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
            let thread_id = thread_id_of(thread.read(cx), cx);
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
                "project": project_json(metadata),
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

        let server = match (self.agent_servers)(&agent, cx) {
            Ok(server) => server,
            Err(error) => return Task::ready(Err(OpenThreadError::failed(error))),
        };
        let project = match find_project(&metadata, cx) {
            Some(Ok(project)) => Task::ready(Ok(project)),
            Some(Err(error)) => return Task::ready(Err(error)),
            None => self.open_project_without_window(&metadata, cx),
        };

        cx.spawn(async move |_, cx| {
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

    fn open_project_without_window(
        &self,
        metadata: &ThreadMetadata,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Project>, OpenThreadError>> {
        let Some(app_state) = AppState::try_global(cx) else {
            return Task::ready(Err(OpenThreadError::failed(
                "Zed hasn't finished starting.",
            )));
        };
        let paths = metadata
            .folder_paths()
            .ordered_paths()
            .cloned()
            .collect::<Vec<_>>();
        let Some(options) = metadata.remote_connection.clone() else {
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
        let connect = (self.remote_connector)(options, cx);
        cx.spawn(async move |_, cx| {
            let remote_client = match connect.await {
                Ok(Some(remote_client)) => remote_client,
                Ok(None) => {
                    return Err(OpenThreadError::failed(format!(
                        "Connecting to {host} was cancelled."
                    )));
                }
                Err(error) if error.is::<InteractiveAuthRequired>() => {
                    return Err(OpenThreadError::RemoteProjectUnavailable { host });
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

fn project_json(metadata: &ThreadMetadata) -> serde_json::Value {
    let paths = metadata
        .folder_paths()
        .ordered_paths()
        .map(|path| path.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let remote = metadata.remote_connection.as_ref().map(|options| {
        #[allow(unreachable_patterns)]
        let kind = match options {
            RemoteConnectionOptions::Ssh(_) => "ssh",
            RemoteConnectionOptions::Wsl(_) => "wsl",
            RemoteConnectionOptions::Docker(_) => "docker",
            _ => "other",
        };
        json!({ "kind": kind, "name": options.display_name() })
    });
    json!({ "paths": paths, "remote": remote })
}

/// A Project that a window shows, or the Host holds, with exactly the Thread's folders.
fn find_project(
    metadata: &ThreadMetadata,
    cx: &App,
) -> Option<Result<Entity<Project>, OpenThreadError>> {
    let window_projects = AppState::try_global(cx)
        .map(|app_state| {
            app_state
                .workspace_store
                .read(cx)
                .workspaces()
                .filter_map(|workspace| workspace.upgrade())
                .map(|workspace| workspace.read(cx).project().clone())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let held_projects = HostThreads::try_global(cx)
        .map(|host_threads| {
            host_threads
                .read(cx)
                .held_projects()
                .cloned()
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let project = window_projects
        .into_iter()
        .chain(held_projects)
        .find(|project| project_matches(project, metadata, cx))?;
    if project.read(cx).is_disconnected(cx) {
        let host = metadata
            .remote_connection
            .as_ref()
            .map(|options| options.display_name())
            .unwrap_or_default();
        return Some(Err(OpenThreadError::RemoteProjectUnavailable { host }));
    }
    Some(Ok(project))
}

fn project_matches(project: &Entity<Project>, metadata: &ThreadMetadata, cx: &App) -> bool {
    let project = project.read(cx);
    let paths = PathList::new(
        &project
            .visible_worktrees(cx)
            .map(|worktree| worktree.read(cx).abs_path())
            .collect::<Vec<_>>(),
    );
    paths == *metadata.folder_paths()
        && metadata.matches_remote_connection(project.remote_connection_options(cx))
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
