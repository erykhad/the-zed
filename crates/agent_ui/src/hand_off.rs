//! Delivers hand-offs: prepared messages that go into a Thread's message
//! editor for the user to review and send. They are never sent from here.

use std::path::PathBuf;

use agent_client_protocol::v2::schema as acp_v2;
use gpui::{App, Entity, Window};
use util::ResultExt as _;
use util::path_list::PathList;
use workspace::{MultiWorkspace, Workspace};

use crate::thread_metadata_store::{ThreadMetadata, ThreadMetadataStore};
use crate::{Agent, AgentInitialContent, AgentPanel, ThreadId};

/// Where a hand-off message goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HandOffDestination {
    Thread(ThreadId),
    /// A New Thread in the folder, with the agent new Threads use.
    NewThread {
        folder: PathBuf,
    },
}

/// The Thread shown in the workspace's agent panel, while the panel is open.
pub fn focused_thread(workspace: &Entity<Workspace>, cx: &App) -> Option<ThreadId> {
    if !AgentPanel::is_visible(workspace, cx) {
        return None;
    }
    let panel = workspace.read(cx).panel::<AgentPanel>(cx)?;
    panel.read(cx).active_thread_id(cx)
}

/// Shows the destination Thread and adds `message` to its message editor,
/// after any draft. A Thread that is mid-turn keeps running. A Thread opens
/// in the workspace for its folders when one is open in the window, else in
/// `workspace`.
pub fn hand_off(
    workspace: &Entity<Workspace>,
    destination: HandOffDestination,
    message: String,
    window: &mut Window,
    cx: &mut App,
) {
    match destination {
        HandOffDestination::Thread(thread_id) => {
            let Some(metadata) = ThreadMetadataStore::try_global(cx)
                .and_then(|store| store.read(cx).entry(thread_id).cloned())
            else {
                log::warn!("no Thread {thread_id:?} to hand off to");
                return;
            };
            let target = workspace_in_window(workspace, cx, |candidate, cx| {
                thread_matches_workspace(&metadata, candidate, cx)
            })
            .unwrap_or_else(|| workspace.clone());
            let Some(panel) = show_agent_panel(workspace, &target, window, cx) else {
                return;
            };
            panel.update(cx, |panel, cx| {
                panel.load_agent_thread(
                    Agent::from(metadata.agent_id.clone()),
                    thread_id,
                    Some(metadata.folder_paths().clone()),
                    metadata.title.clone(),
                    true,
                    window,
                    cx,
                );
                if let Some(conversation_view) =
                    panel.conversation_view_for_id(&thread_id, cx).cloned()
                {
                    conversation_view.update(cx, |conversation_view, cx| {
                        conversation_view.insert_hand_off(message, window, cx)
                    });
                }
            });
        }
        HandOffDestination::NewThread { folder } => {
            let folder_list = PathList::new(std::slice::from_ref(&folder));
            let (target, work_dirs) = match workspace_in_window(workspace, cx, |candidate, cx| {
                workspace_paths(candidate, cx) == folder_list
            }) {
                Some(target) => (target, None),
                None => {
                    let contains_folder = workspace
                        .read(cx)
                        .root_paths(cx)
                        .iter()
                        .any(|root| folder.starts_with(root));
                    (workspace.clone(), (!contains_folder).then_some(folder_list))
                }
            };
            let Some(panel) = show_agent_panel(workspace, &target, window, cx) else {
                return;
            };
            panel.update(cx, |panel, cx| {
                panel.external_thread(
                    None,
                    None,
                    work_dirs,
                    None,
                    Some(AgentInitialContent::ContentBlock {
                        blocks: vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                            message,
                        ))],
                        auto_submit: false,
                    }),
                    true,
                    window,
                    cx,
                );
            });
        }
    }
}

/// Loads a Thread in the agent panel of a workspace for its folders, in
/// any window, without focusing it, so an automatic message can reach it.
/// Returns false when no window has such a workspace.
pub fn load_thread_without_focus(thread_id: ThreadId, cx: &mut App) -> bool {
    let Some(metadata) = ThreadMetadataStore::try_global(cx)
        .and_then(|store| store.read(cx).entry(thread_id).cloned())
    else {
        return false;
    };
    for window in cx.windows() {
        let Some(multi_workspace) = window.downcast::<MultiWorkspace>() else {
            continue;
        };
        let Some(workspace) = multi_workspace.read(cx).ok().and_then(|multi_workspace| {
            multi_workspace
                .workspaces()
                .find(|workspace| thread_matches_workspace(&metadata, workspace, cx))
                .cloned()
        }) else {
            continue;
        };
        let Some(panel) = workspace.read(cx).panel::<AgentPanel>(cx) else {
            continue;
        };
        multi_workspace
            .update(cx, |_, window, cx| {
                panel.update(cx, |panel, cx| {
                    panel.load_agent_thread(
                        Agent::from(metadata.agent_id.clone()),
                        thread_id,
                        Some(metadata.folder_paths().clone()),
                        metadata.title.clone(),
                        false,
                        window,
                        cx,
                    )
                })
            })
            .log_err();
        return true;
    }
    false
}

fn workspace_paths(workspace: &Entity<Workspace>, cx: &App) -> PathList {
    PathList::new(&workspace.read(cx).root_paths(cx))
}

fn thread_matches_workspace(
    metadata: &ThreadMetadata,
    workspace: &Entity<Workspace>,
    cx: &App,
) -> bool {
    workspace_paths(workspace, cx) == *metadata.folder_paths()
        && metadata.matches_remote_connection(
            workspace
                .read(cx)
                .project()
                .read(cx)
                .remote_connection_options(cx),
        )
}

/// The first workspace of `workspace`'s window that matches, trying
/// `workspace` itself first.
fn workspace_in_window(
    workspace: &Entity<Workspace>,
    cx: &App,
    matches: impl Fn(&Entity<Workspace>, &App) -> bool,
) -> Option<Entity<Workspace>> {
    if matches(workspace, cx) {
        return Some(workspace.clone());
    }
    let multi_workspace = workspace.read(cx).multi_workspace()?.upgrade()?;
    multi_workspace
        .read(cx)
        .workspaces()
        .find(|candidate| matches(candidate, cx))
        .cloned()
}

/// Makes `target` the window's active workspace and focuses its agent panel.
fn show_agent_panel(
    workspace: &Entity<Workspace>,
    target: &Entity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) -> Option<Entity<AgentPanel>> {
    if target != workspace
        && let Some(multi_workspace) = workspace
            .read(cx)
            .multi_workspace()
            .and_then(|multi_workspace| multi_workspace.upgrade())
    {
        multi_workspace.update(cx, |multi_workspace, cx| {
            multi_workspace.activate(target.clone(), None, window, cx)
        });
    }
    let Some(panel) = target.read(cx).panel::<AgentPanel>(cx) else {
        log::warn!("no agent panel to hand off to");
        return None;
    };
    target.update(cx, |workspace, cx| {
        workspace.focus_panel::<AgentPanel>(window, cx);
    });
    Some(panel)
}
