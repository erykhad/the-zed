use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow};
use gpui::{App, AppContext as _, Entity, Task};
use project::Project;
use rpc::AnyProtoClient;

/// In a remote project, global skills come from the remote machine's
/// `~/.agents/skills`, not the local one. The remote server loads and watches
/// them, and tells the project when they change.
pub fn global_skills_are_remote(project: &Project) -> bool {
    project.is_via_remote_server()
}

fn remote_server_client(project: &Entity<Project>, cx: &App) -> Result<AnyProtoClient> {
    let remote_client = project
        .read(cx)
        .remote_client()
        .context("project has no remote server")?;
    Ok(remote_client.read(cx).proto_client())
}

/// Writes a new skill to the remote's `~/.agents/skills`, creating the
/// directory if needed. Returns the new `SKILL.md` path.
pub fn create_remote_global_skill(
    project: &Entity<Project>,
    name: &str,
    description: &str,
    body: &str,
    disable_model_invocation: bool,
    cx: &App,
) -> Task<Result<PathBuf>> {
    let client = match remote_server_client(project, cx) {
        Ok(client) => client,
        Err(error) => return Task::ready(Err(error)),
    };
    let request = client.request(proto::CreateGlobalSkill {
        project_id: proto::REMOTE_SERVER_PROJECT_ID,
        name: name.to_string(),
        description: description.to_string(),
        body: body.to_string(),
        disable_model_invocation,
    });
    cx.background_spawn(async move {
        let response = request.await.map_err(without_rpc_request_name)?;
        Ok(PathBuf::from(response.skill_file_path))
    })
}

/// Moves a skill directory in the remote's `~/.agents/skills` to the trash.
pub fn trash_remote_global_skill(
    project: &Entity<Project>,
    directory_path: &Path,
    cx: &App,
) -> Task<Result<()>> {
    let path_style = project.read(cx).path_style(cx);
    let Some(directory_name) = path_style
        .file_name(directory_path)
        .map(|name| name.to_string_lossy().into_owned())
    else {
        return Task::ready(Err(anyhow!(
            "{} is not a skill directory",
            directory_path.display()
        )));
    };
    let client = match remote_server_client(project, cx) {
        Ok(client) => client,
        Err(error) => return Task::ready(Err(error)),
    };
    let request = client.request(proto::TrashGlobalSkill {
        project_id: proto::REMOTE_SERVER_PROJECT_ID,
        directory_name,
    });
    cx.background_spawn(async move {
        request.await.map_err(without_rpc_request_name)?;
        Ok(())
    })
}

/// The remote's own error message, which the UI shows, without the "RPC request
/// ... failed" wrapper around it.
fn without_rpc_request_name(error: anyhow::Error) -> anyhow::Error {
    match error
        .chain()
        .find_map(|cause| cause.downcast_ref::<proto::RpcError>())
    {
        Some(rpc_error) => anyhow!(rpc_error.raw_message().to_string()),
        None => error,
    }
}
