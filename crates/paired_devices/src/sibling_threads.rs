//! Lets Zed's agent start Threads from a Thread whose Project has no window.
//!
//! In a window, the agent panel starts them. Without one, the Host does, except in a fresh git
//! worktree: creating one opens a new workspace in the window.

use std::rc::Rc;

use acp_thread::{AgentConnection, AgentModelId};
use agent::{
    AvailableAgent, AvailableAgents, NativeAgentConnection, SiblingThreadHost, SiblingThreadInfo,
    SiblingThreadRequest,
};
use agent_client_protocol::v2::schema as acp_v2;
use agent_ui::{Agent, HostThreads};
use anyhow::{Result, anyhow};
use gpui::{App, AsyncApp, Task, TaskExt as _, WeakEntity};
use project::Project;

use crate::{
    projects::{ProjectLocation, available_agents},
    threads::{StartedThread, ThreadDirectory},
};

pub(crate) const NEW_WORKTREE_NEEDS_A_WINDOW: &str = "Starting a Thread in a new git worktree needs \
    this Project open in a Zed window, and it has none. Ask the user to open the Project in Zed on \
    their computer, or start the Thread without a new worktree.";

/// Makes the Host start the sibling Threads of Zed's agent on `connection`, if it's Zed's agent.
/// Call it only for Projects no window shows: a window's agent panel installs its own.
pub(crate) fn install(
    connection: &Rc<dyn AgentConnection>,
    directory: WeakEntity<ThreadDirectory>,
    project: WeakEntity<Project>,
    cx: &mut App,
) {
    let Some(native) = connection.clone().downcast::<NativeAgentConnection>() else {
        return;
    };
    native.0.update(cx, |agent, _| {
        agent.set_sibling_thread_host(Rc::new(HostSiblingThreads { directory, project }));
    });
}

pub(crate) struct HostSiblingThreads {
    pub(crate) directory: WeakEntity<ThreadDirectory>,
    pub(crate) project: WeakEntity<Project>,
}

impl SiblingThreadHost for HostSiblingThreads {
    fn create_sibling_thread(
        &self,
        request: SiblingThreadRequest,
        cx: &mut AsyncApp,
    ) -> Task<Result<SiblingThreadInfo>> {
        if request.use_new_worktree {
            return Task::ready(Err(anyhow!(NEW_WORKTREE_NEEDS_A_WINDOW)));
        }
        let directory = self.directory.clone();
        let project = self.project.clone();
        cx.spawn(async move |cx| {
            let agent = match request.agent_id.as_deref() {
                None => Agent::NativeAgent,
                Some(id) => {
                    let known = cx.update(|cx| available_agents(cx).iter().any(|a| a.id == id));
                    if !known {
                        return Err(anyhow!(
                            "Unknown agent id {id:?}. Call `list_agents_and_models` \
                             to see the agents available for `create_thread`."
                        ));
                    }
                    Agent::from(project::AgentId(id.to_string().into()))
                }
            };
            let location = project
                .read_with(cx, |project, cx| ProjectLocation::of_project(project, cx))
                .map_err(|_| anyhow!("The Project is no longer open"))?;
            let start = directory.update(cx, |directory, cx| {
                directory.start_thread(location, agent.clone(), cx)
            })?;
            let StartedThread { thread_id, opened } = start
                .await
                .map_err(|error| anyhow!(error.to_rpc_error().message))?;
            let thread = opened.thread;

            if let Some(model) = request.model.clone() {
                let model_selector = thread.read_with(cx, |thread, _| {
                    thread.connection().model_selector(thread.session_id())
                });
                if let Some(model_selector) = model_selector {
                    cx.update(|cx| model_selector.select_model(AgentModelId::new(model), cx))
                        .await?;
                }
            }
            thread.update(cx, |thread, cx| {
                thread
                    .set_title(request.title.clone(), cx)
                    .detach_and_log_err(cx);
            });
            let submission = thread.update(cx, |thread, cx| {
                thread.send(
                    vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                        request.prompt.clone(),
                    ))],
                    cx,
                )
            });
            let held = cx.update(|cx| {
                HostThreads::global(cx).update(cx, |host_threads, cx| {
                    host_threads.hold_running_thread(thread_id, agent.clone(), thread.clone(), cx)
                })
            });
            if !held {
                log::error!("the Host couldn't hold the Thread it started for Zed's agent");
            }
            cx.spawn(async move |_| {
                if let Err(error) = submission.await {
                    log::error!("couldn't send the first message of a new Thread: {error:#}");
                }
            })
            .detach();

            Ok(SiblingThreadInfo {
                title: request.title,
                agent_id: agent.id().to_string(),
                model: request.model,
                warning: None,
            })
        })
    }

    fn list_available_agents(&self, cx: &mut App) -> Result<AvailableAgents> {
        let native = agent::available_native_agent(cx);
        let agents = std::iter::once(native)
            .chain(
                available_agents(cx)
                    .into_iter()
                    .filter(|agent| agent.id != agent::ZED_AGENT_ID.as_ref())
                    .map(|agent| AvailableAgent {
                        id: agent.id,
                        name: agent.name.into(),
                        is_native: false,
                        models: Vec::new(),
                    }),
            )
            .collect();
        Ok(AvailableAgents { agents })
    }
}
