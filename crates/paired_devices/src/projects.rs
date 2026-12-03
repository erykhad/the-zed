//! The Projects a Paired Device can start Threads in, and the agents it can start them with.

use std::{path::PathBuf, rc::Rc};

use agent_ui::{Agent, thread_metadata_store::ThreadMetadata};
use anyhow::Result;
use gpui::{App, Task};
use project::{
    AgentId, AgentRegistryStore, Project, ProjectGroupKey,
    agent_server_store::AllAgentServersSettings, agent_server_store::CustomAgentServerSettings,
};
use remote::{RemoteConnectionIdentity, RemoteConnectionOptions};
use settings::Settings as _;
use sha2::{Digest as _, Sha256};
use util::path_list::PathList;
use workspace::{AppState, RecentWorkspace, SerializedWorkspaceLocation, WorkspaceDb};

use crate::acp_endpoint::{AvailableAgent, KnownProject, RemoteHost, RemoteKind};

/// Reads Zed's recent Projects, as Open Recent shows them. Tests replace it.
pub(crate) type RecentProjectsSource = Rc<dyn Fn(&mut App) -> Task<Result<Vec<RecentWorkspace>>>>;

pub(crate) fn recent_projects_from_db() -> RecentProjectsSource {
    Rc::new(|cx| {
        let Some(app_state) = AppState::try_global(cx) else {
            return Task::ready(Ok(Vec::new()));
        };
        let fs = app_state.fs.clone();
        let db = WorkspaceDb::global(cx);
        cx.background_executor()
            .spawn(async move { db.recent_project_workspaces(fs.as_ref()).await })
    })
}

/// A Project's folders and the remote host they're on.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ProjectLocation {
    pub paths: PathList,
    pub remote: Option<RemoteConnectionOptions>,
}

impl ProjectLocation {
    pub(crate) fn of_project(project: &Project, cx: &App) -> Self {
        Self {
            paths: PathList::new(
                &project
                    .visible_worktrees(cx)
                    .map(|worktree| worktree.read(cx).abs_path())
                    .collect::<Vec<_>>(),
            ),
            remote: project.remote_connection_options(cx).cloned(),
        }
    }

    /// Whether `other` has the same folders on the same computer.
    pub(crate) fn same_as(&self, other: &ProjectLocation) -> bool {
        self.paths == other.paths
            && self.remote.as_ref().map(|options| options.identity())
                == other.remote.as_ref().map(|options| options.identity())
    }

    pub(crate) fn of_thread(metadata: &ThreadMetadata) -> Self {
        Self {
            paths: metadata.folder_paths().clone(),
            remote: metadata.remote_connection.clone(),
        }
    }

    /// Identifies the Project on the Paired Device API. It's derived from the folders and the
    /// host, written out field by field so that it stays the same across Zed versions.
    pub(crate) fn id(&self) -> String {
        let mut key = match self.remote.as_ref().map(|options| options.identity()) {
            None => "local".to_string(),
            Some(RemoteConnectionIdentity::Ssh {
                host,
                username,
                port,
            }) => format!(
                "ssh\0{host}\0{}\0{}",
                username.unwrap_or_default(),
                port.map(|port| port.to_string()).unwrap_or_default()
            ),
            Some(RemoteConnectionIdentity::Wsl { distro_name, user }) => {
                format!("wsl\0{distro_name}\0{}", user.unwrap_or_default())
            }
            Some(RemoteConnectionIdentity::Docker {
                container_id,
                remote_user,
            }) => format!("docker\0{container_id}\0{remote_user}"),
            // Test-only identities.
            #[allow(unreachable_patterns)]
            Some(identity) => format!("{identity:?}"),
        };
        for path in self.paths.paths() {
            key.push('\0');
            key.push_str(&path.to_string_lossy());
        }
        let digest = Sha256::digest(key.as_bytes());
        digest[..16]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    pub(crate) fn ordered_paths(&self) -> Vec<PathBuf> {
        self.paths.ordered_paths().cloned().collect()
    }

    pub(crate) fn remote_host(&self) -> Option<RemoteHost> {
        self.remote.as_ref().map(|options| {
            #[allow(unreachable_patterns)]
            let kind = match options {
                RemoteConnectionOptions::Ssh(_) => RemoteKind::Ssh,
                RemoteConnectionOptions::Wsl(_) => RemoteKind::Wsl,
                RemoteConnectionOptions::Docker(_) => RemoteKind::Docker,
                _ => RemoteKind::Other,
            };
            RemoteHost {
                kind,
                name: options.display_name(),
            }
        })
    }

    fn known_project(&self, group: &ProjectGroupKey) -> KnownProject {
        KnownProject {
            id: self.id(),
            name: group.display_name(&Default::default()).to_string(),
            paths: self.ordered_paths(),
            remote: self.remote_host(),
            unavailable: None,
        }
    }
}

/// Every Project Zed knows: the recent Projects, newest first and grouped the way Open Recent
/// groups them, then the Projects of the Threads a device can list that aren't among them.
pub(crate) fn known_projects(
    recent: Vec<RecentWorkspace>,
    threads: &[&ThreadMetadata],
) -> Vec<(ProjectLocation, KnownProject)> {
    let mut groups = Vec::<ProjectGroupKey>::new();
    let mut projects = Vec::new();
    let mut add = |location: ProjectLocation, group: ProjectGroupKey| {
        if location.paths.is_empty() || groups.iter().any(|known| known.matches_identity(&group)) {
            return;
        }
        projects.push((location.clone(), location.known_project(&group)));
        groups.push(group);
    };

    for workspace in recent {
        let group = workspace.project_group_key();
        let remote = match workspace.location {
            SerializedWorkspaceLocation::Local => None,
            SerializedWorkspaceLocation::Remote(options) => Some(options),
        };
        add(
            ProjectLocation {
                paths: workspace.paths,
                remote,
            },
            group,
        );
    }

    let mut threads = threads.to_vec();
    threads.sort_by_key(|metadata| std::cmp::Reverse(metadata.updated_at));
    for metadata in threads {
        let group = ProjectGroupKey::from_worktree_paths(
            &metadata.worktree_paths,
            metadata.remote_connection.clone(),
        );
        add(ProjectLocation::of_thread(metadata), group);
    }
    projects
}

/// The agent from [`available_agents`] with ID `id`, or Zed's agent when there's no ID. `None`
/// when no such agent is configured.
pub(crate) fn agent_by_id(id: Option<&str>, cx: &App) -> Option<Agent> {
    match id {
        None => Some(Agent::NativeAgent),
        Some(id) => available_agents(cx)
            .iter()
            .any(|agent| agent.id == id)
            .then(|| Agent::from(AgentId(id.to_string().into()))),
    }
}

/// Zed's agent, then the external agents configured in settings.
pub(crate) fn available_agents(cx: &App) -> Vec<AvailableAgent> {
    let mut agents = vec![AvailableAgent {
        id: agent::ZED_AGENT_ID.to_string(),
        name: agent::ZED_AGENT_ID.to_string(),
    }];
    let registry = AgentRegistryStore::try_global(cx);
    let mut external = AllAgentServersSettings::get_global(cx)
        .iter()
        .filter_map(|(id, settings)| {
            let name = match settings {
                CustomAgentServerSettings::Custom { .. } => id.clone(),
                CustomAgentServerSettings::Registry { .. } => {
                    let registry_agent = registry.as_ref().and_then(|registry| {
                        registry
                            .read(cx)
                            .agents()
                            .iter()
                            .find(|agent| agent.id().as_ref() == id.as_str())
                            .cloned()
                    });
                    match registry_agent {
                        Some(agent) if !agent.supports_current_platform() => return None,
                        Some(agent) => agent.name().to_string(),
                        // The registry hasn't loaded yet.
                        None => id.clone(),
                    }
                }
            };
            Some(AvailableAgent {
                id: id.clone(),
                name,
            })
        })
        .collect::<Vec<_>>();
    external.sort_by(|left, right| left.name.cmp(&right.name));
    agents.extend(external);
    agents
}
