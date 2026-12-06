use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow};
use gpui::{App, AppContext as _, Entity, Task};
use project::Project;
use proto::RequestMessage;

use crate::{AGENTS_DIR_NAME, SKILLS_DIR_NAME, Skill, SkillLoadError};

/// Sends `request` to the project's remote server, which loads and watches the remote machine's
/// `~/.agents/skills`, the global skills of a remote project.
fn remote_server_request<T: RequestMessage>(
    project: &Entity<Project>,
    request: T,
    cx: &App,
) -> impl Future<Output = Result<T::Response>> + use<T> {
    let response = project
        .read(cx)
        .remote_client()
        .context("project has no remote server")
        .map(|remote_client| remote_client.read(cx).proto_client().request(request));
    async move { response?.await }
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
    let request = remote_server_request(
        project,
        proto::CreateGlobalSkill {
            project_id: proto::REMOTE_SERVER_PROJECT_ID,
            name: name.to_string(),
            description: description.to_string(),
            body: body.to_string(),
            disable_model_invocation,
        },
        cx,
    );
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
    let request = remote_server_request(
        project,
        proto::TrashGlobalSkill {
            project_id: proto::REMOTE_SERVER_PROJECT_ID,
            directory_name,
        },
        cx,
    );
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

pub fn load_remote_global_skills(
    project: &Entity<Project>,
    cx: &App,
) -> Task<Vec<Result<Skill, SkillLoadError>>> {
    let request = remote_server_request(
        project,
        proto::GetGlobalSkills {
            project_id: proto::REMOTE_SERVER_PROJECT_ID,
        },
        cx,
    );
    cx.background_spawn(async move {
        let response = match request.await {
            Ok(response) => response,
            Err(error) => return vec![Err(remote_skills_load_error(error))],
        };
        response
            .results
            .into_iter()
            .filter_map(|result| match result.variant? {
                proto::global_skill_load_result::Variant::Skill(skill) => {
                    Some(Ok(Skill::from_proto(skill)))
                }
                proto::global_skill_load_result::Variant::Error(error) => {
                    Some(Err(SkillLoadError::from_proto(error)))
                }
            })
            .collect()
    })
}

fn remote_skills_load_error(error: anyhow::Error) -> SkillLoadError {
    SkillLoadError {
        path: PathBuf::from(format!("~/{}/{}", AGENTS_DIR_NAME, SKILLS_DIR_NAME)),
        message: format!("Failed to load global skills from the remote machine: {error:#}"),
    }
}
