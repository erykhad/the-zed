//! One Paired Device's sessions: the Threads it has loaded, kept in sync with it live.

use std::pin::pin;

use acp_thread::{AcpThread, AcpThreadEvent, MessageQueue, PermissionRequestId};
use action_log::DiffStats;
use agent_client_protocol::{
    Error as RpcError, ErrorCode,
    v1::{self, schema as acp},
    v2::schema as acp_v2,
};
use agent_ui::{HostThreads, ThreadId};
use collections::HashMap;
use futures::channel::oneshot;
use gpui::{
    App, AsyncApp, Context, Entity, EntityId, Subscription, Task, TaskExt as _, WeakEntity,
};
use project::{File, ProjectPath};
use serde_json::json;
use util::{ResultExt as _, path_list::PathList};

use crate::{
    acp_endpoint::{
        AgentsResponse, ChangedFile, ChangedFilesRequest, ChangedFilesResponse, DeviceConnectionTo,
        DeviceRequest, MessageQueueNotification, PermissionWithdrawnNotification, ProjectsResponse,
        PullRequestsResponse, QueuedMessage, ThreadPullRequest, ThreadPullRequestsNotification,
        ThreadStatusNotification,
    },
    permissions,
    projects::{agent_by_id, available_agents},
    pull_requests, session_config,
    thread_mirror::ThreadMirror,
    threads::{
        OpenThreadError, OpenedThread, StartedThread, ThreadDirectory, ThreadDirectoryEvent,
        session_id,
    },
};

pub(crate) struct DeviceSessions {
    connection: DeviceConnectionTo,
    directory: Entity<ThreadDirectory>,
    open_sessions: HashMap<ThreadId, OpenSession>,
    next_prompt_id: usize,
    /// The listed Threads' pull requests as the device was last told, for Threads that have any.
    pull_requests: HashMap<ThreadId, Vec<ThreadPullRequest>>,
    _directory_subscription: Subscription,
    _pull_request_subscriptions: Vec<Subscription>,
}

struct OpenSession {
    thread: Entity<AcpThread>,
    mirror: ThreadMirror,
    /// The device's prompts whose turn hasn't ended yet.
    pending_prompts: Vec<PendingPrompt>,
    /// The permission requests the device was asked and hasn't answered, from the Thread and
    /// from its subagents.
    permission_prompts: HashMap<PermissionRequestId, PermissionPrompt>,
    /// The Thread's subagents, at any depth, whose permission requests the device is asked as
    /// part of this session, so that the Thread doesn't stall waiting for them.
    subagents: HashMap<EntityId, Subscription>,
    _subscriptions: [Subscription; 2],
}

struct PermissionPrompt {
    /// The Thread or subagent Thread that asked.
    thread: WeakEntity<AcpThread>,
    tool_call_id: acp::ToolCallId,
    /// Dropping it stops waiting for the device's answer, which also cancels the request on
    /// the device.
    _withdraw: oneshot::Sender<()>,
}

struct PendingPrompt {
    id: usize,
    responder: v1::Responder<acp::PromptResponse>,
}

impl DeviceSessions {
    pub(crate) fn new(
        connection: DeviceConnectionTo,
        directory: Entity<ThreadDirectory>,
        cx: &mut Context<Self>,
    ) -> Self {
        let directory_subscription = cx.subscribe(&directory, |this, _, event, _| match event {
            ThreadDirectoryEvent::StatusChanged { thread_id, status } => {
                this.connection
                    .send_notification(ThreadStatusNotification {
                        session_id: session_id(*thread_id),
                        status: *status,
                    })
                    .log_err();
            }
        });
        cx.on_release(|this, cx| {
            let thread_ids = this.open_sessions.keys().copied().collect::<Vec<_>>();
            close_for_device(thread_ids, cx);
        })
        .detach();
        // A Thread's pull requests change with the store, and a Thread becomes listed or stops
        // being listed with its metadata.
        let mut pull_request_subscriptions = Vec::new();
        if let Some(store) = github::PullRequestStore::global(cx) {
            pull_request_subscriptions
                .push(cx.observe(&store, |this, _, cx| this.send_pull_request_changes(cx)));
        }
        if let Some(metadata) = agent_ui::thread_metadata_store::ThreadMetadataStore::try_global(cx)
        {
            pull_request_subscriptions
                .push(cx.observe(&metadata, |this, _, cx| this.send_pull_request_changes(cx)));
        }
        let mut pull_requests = pull_requests::listed_pull_requests(cx);
        pull_requests.retain(|_, list| !list.is_empty());
        Self {
            connection,
            directory,
            open_sessions: HashMap::default(),
            next_prompt_id: 0,
            pull_requests,
            _directory_subscription: directory_subscription,
            _pull_request_subscriptions: pull_request_subscriptions,
        }
    }

    /// Sends `_zed/thread_pull_requests` for each listed Thread whose pull requests changed.
    fn send_pull_request_changes(&mut self, cx: &App) {
        let mut listed = pull_requests::listed_pull_requests(cx);
        let mut changed = listed
            .iter()
            .filter(|(thread_id, list)| {
                self.pull_requests
                    .get(thread_id)
                    .map_or(!list.is_empty(), |sent| sent != *list)
            })
            .map(|(thread_id, list)| (*thread_id, list.clone()))
            .collect::<Vec<_>>();
        changed.sort_by_key(|(thread_id, _)| thread_id.to_key_string());
        for (thread_id, pull_requests) in changed {
            self.connection
                .send_notification(ThreadPullRequestsNotification {
                    session_id: session_id(thread_id),
                    pull_requests,
                })
                .log_err();
        }
        listed.retain(|_, list| !list.is_empty());
        self.pull_requests = listed;
    }

    fn pull_request_thread_id(&self, session_id: &acp::SessionId, cx: &App) -> Option<ThreadId> {
        self.directory.read(cx).thread_id(session_id, cx)
    }

    pub(crate) fn handle_request(&mut self, request: DeviceRequest, cx: &mut Context<Self>) {
        match request {
            DeviceRequest::ListSessions(request, responder) => {
                let sessions = self
                    .directory
                    .read(cx)
                    .list_sessions(request.cwd.as_deref(), cx);
                responder
                    .respond(acp::ListSessionsResponse::new(sessions))
                    .log_err();
            }
            DeviceRequest::LoadSession(request, responder) => {
                let Some(thread_id) = self.directory.read(cx).thread_id(&request.session_id, cx)
                else {
                    responder
                        .respond_with_error(OpenThreadError::NotFound.to_rpc_error())
                        .log_err();
                    return;
                };
                let open = self
                    .directory
                    .update(cx, |directory, cx| directory.open_thread(thread_id, cx));
                cx.spawn(async move |this, cx| {
                    let opened = match open.await {
                        Ok(opened) => opened,
                        Err(error) => {
                            responder.respond_with_error(error.to_rpc_error()).log_err();
                            return;
                        }
                    };
                    let Some(config_options) = attach(this, thread_id, opened, cx).await else {
                        return;
                    };
                    responder
                        .respond(acp::LoadSessionResponse::new().config_options(config_options))
                        .log_err();
                })
                .detach();
            }
            DeviceRequest::CloseSession(request, responder) => {
                if let Some(thread_id) = self.directory.read(cx).thread_id(&request.session_id, cx)
                    && self.open_sessions.remove(&thread_id).is_some()
                {
                    close_for_device(vec![thread_id], cx);
                }
                responder
                    .respond(acp::CloseSessionResponse::new())
                    .log_err();
            }
            DeviceRequest::ChangedFiles(request, responder) => {
                match self.changed_files(&request, cx) {
                    Ok(files) => responder.respond(ChangedFilesResponse { files }).log_err(),
                    Err(error) => responder.respond_with_error(error.to_rpc_error()).log_err(),
                };
            }
            DeviceRequest::Prompt(request, responder) => self.prompt(request, responder, cx),
            DeviceRequest::Cancel(notification) => self.cancel(&notification.session_id, cx),
            DeviceRequest::Projects(responder) => {
                let projects = self
                    .directory
                    .update(cx, |directory, cx| directory.known_projects(cx));
                cx.spawn(async move |_, _| {
                    let projects = projects
                        .await
                        .into_iter()
                        .map(|(_, project)| project)
                        .collect();
                    responder.respond(ProjectsResponse { projects }).log_err();
                })
                .detach();
            }
            DeviceRequest::Agents(responder) => {
                responder
                    .respond(AgentsResponse {
                        agents: available_agents(cx),
                    })
                    .log_err();
            }
            DeviceRequest::NewSession(request, responder) => {
                self.new_session(request, responder, cx)
            }
            DeviceRequest::SetConfigOption(request, responder) => {
                self.set_config_option(request, responder, cx)
            }
            DeviceRequest::PullRequests(responder) => {
                responder
                    .respond(PullRequestsResponse {
                        threads: pull_requests::pull_requests_response(cx),
                    })
                    .log_err();
            }
            DeviceRequest::PullRequestDiscussion(request, responder) => {
                match self.pull_request_thread_id(&request.session_id, cx) {
                    Some(thread_id) => pull_requests::discussion(thread_id, request, responder, cx),
                    None => {
                        responder.respond_with_error(not_found_error()).log_err();
                    }
                }
            }
            DeviceRequest::PullRequestChecks(request, responder) => {
                match self.pull_request_thread_id(&request.session_id, cx) {
                    Some(thread_id) => pull_requests::checks(thread_id, request, responder, cx),
                    None => {
                        responder.respond_with_error(not_found_error()).log_err();
                    }
                }
            }
            DeviceRequest::DiscussionMessage(request, responder) => {
                match self.pull_request_thread_id(&request.session_id, cx) {
                    Some(thread_id) => {
                        pull_requests::discussion_message(thread_id, request, responder, cx)
                    }
                    None => {
                        responder.respond_with_error(not_found_error()).log_err();
                    }
                }
            }
            DeviceRequest::FixChecksMessage(request, responder) => {
                match self.pull_request_thread_id(&request.session_id, cx) {
                    Some(thread_id) => {
                        pull_requests::fix_checks_message(thread_id, request, responder, cx)
                    }
                    None => {
                        responder.respond_with_error(not_found_error()).log_err();
                    }
                }
            }
            DeviceRequest::ResolveReviewConversation(request, responder) => {
                match self.pull_request_thread_id(&request.session_id, cx) {
                    Some(thread_id) => pull_requests::resolve_review_conversation(
                        thread_id, request, responder, cx,
                    ),
                    None => {
                        responder.respond_with_error(not_found_error()).log_err();
                    }
                }
            }
            DeviceRequest::ReplyToReviewConversation(request, responder) => {
                match self.pull_request_thread_id(&request.session_id, cx) {
                    Some(thread_id) => pull_requests::reply_to_review_conversation(
                        thread_id, request, responder, cx,
                    ),
                    None => {
                        responder.respond_with_error(not_found_error()).log_err();
                    }
                }
            }
            DeviceRequest::SetWatch(request, responder) => {
                match self.pull_request_thread_id(&request.session_id, cx) {
                    Some(thread_id) => pull_requests::set_watch(thread_id, request, responder, cx),
                    None => {
                        responder.respond_with_error(not_found_error()).log_err();
                    }
                }
            }
            DeviceRequest::SetWakeOnFailedChecks(request, responder) => {
                match self.pull_request_thread_id(&request.session_id, cx) {
                    Some(thread_id) => {
                        pull_requests::set_wake_on_failed_checks(thread_id, request, responder, cx)
                    }
                    None => {
                        responder.respond_with_error(not_found_error()).log_err();
                    }
                }
            }
            DeviceRequest::MergeOptions(request, responder) => {
                match self.pull_request_thread_id(&request.session_id, cx) {
                    Some(thread_id) => {
                        pull_requests::merge_options(thread_id, request, responder, cx)
                    }
                    None => {
                        responder.respond_with_error(not_found_error()).log_err();
                    }
                }
            }
            DeviceRequest::MergePullRequest(request, responder) => {
                match self.pull_request_thread_id(&request.session_id, cx) {
                    Some(thread_id) => {
                        pull_requests::merge_pull_request(thread_id, request, responder, cx)
                    }
                    None => {
                        responder.respond_with_error(not_found_error()).log_err();
                    }
                }
            }
            DeviceRequest::EnableAutoMerge(request, responder) => {
                match self.pull_request_thread_id(&request.session_id, cx) {
                    Some(thread_id) => {
                        pull_requests::enable_auto_merge(thread_id, request, responder, cx)
                    }
                    None => {
                        responder.respond_with_error(not_found_error()).log_err();
                    }
                }
            }
            DeviceRequest::DisableAutoMerge(request, responder) => {
                match self.pull_request_thread_id(&request.session_id, cx) {
                    Some(thread_id) => {
                        pull_requests::disable_auto_merge(thread_id, request, responder, cx)
                    }
                    None => {
                        responder.respond_with_error(not_found_error()).log_err();
                    }
                }
            }
        }
    }

    /// Starts a Thread in a known Project with the agent the device chose in `_meta.zed`, or
    /// the agent new Threads use in the agent panel, and opens it on the device.
    fn new_session(
        &mut self,
        request: acp::NewSessionRequest,
        responder: v1::Responder<acp::NewSessionResponse>,
        cx: &mut Context<Self>,
    ) {
        let zed_meta = request.meta.as_ref().and_then(|meta| meta.get("zed"));
        let meta_string = |key: &str| {
            zed_meta
                .and_then(|zed| zed.get(key))
                .and_then(|value| value.as_str())
                .map(str::to_owned)
        };
        let project_id = meta_string("projectId");
        let agent = match meta_string("agent") {
            Some(agent_id) => match agent_by_id(&agent_id, cx) {
                Some(agent) => Task::ready(Some(agent)),
                None => {
                    responder
                        .respond_with_error(OpenThreadError::UnknownAgent(agent_id).to_rpc_error())
                        .log_err();
                    return;
                }
            },
            None => agent_ui::default_agent(cx),
        };
        let requested_paths = PathList::new(
            &std::iter::once(request.cwd)
                .chain(request.additional_directories)
                .collect::<Vec<_>>(),
        );
        let known_projects = self
            .directory
            .update(cx, |directory, cx| directory.known_projects(cx));
        let directory = self.directory.clone();
        cx.spawn(async move |this, cx| {
            let Some(agent) = agent.await else {
                responder
                    .respond_with_error(OpenThreadError::NoDefaultAgent.to_rpc_error())
                    .log_err();
                return;
            };
            // Without a Project ID, a plain ACP client can still start a Thread in a local
            // Project by its folders.
            let location = known_projects
                .await
                .into_iter()
                .map(|(location, _)| location)
                .find(|location| match &project_id {
                    Some(project_id) => location.id() == *project_id,
                    None => location.remote.is_none() && location.paths == requested_paths,
                });
            let Some(location) = location else {
                responder
                    .respond_with_error(OpenThreadError::UnknownProject.to_rpc_error())
                    .log_err();
                return;
            };
            let start = directory.update(cx, |directory, cx| {
                directory.start_thread(location, agent, cx)
            });
            let StartedThread { thread_id, opened } = match start.await {
                Ok(started) => started,
                Err(error) => {
                    responder.respond_with_error(error.to_rpc_error()).log_err();
                    return;
                }
            };
            let Some(config_options) = attach(this, thread_id, opened, cx).await else {
                return;
            };
            responder
                .respond(
                    acp::NewSessionResponse::new(session_id(thread_id))
                        .config_options(config_options),
                )
                .log_err();
        })
        .detach();
    }

    fn set_config_option(
        &mut self,
        request: acp::SetSessionConfigOptionRequest,
        responder: v1::Responder<acp::SetSessionConfigOptionResponse>,
        cx: &mut Context<Self>,
    ) {
        let Some(open_session) = self
            .open_session_id(&request.session_id, cx)
            .and_then(|thread_id| self.open_sessions.get(&thread_id))
        else {
            responder.respond_with_error(not_open_error()).log_err();
            return;
        };
        let set = session_config::set_config_option(
            &open_session.thread,
            &request.config_id,
            request.value,
            cx,
        );
        cx.spawn(async move |_, _| {
            let result = match set.await {
                Ok(options) => responder.respond(acp::SetSessionConfigOptionResponse::new(options)),
                Err(error) => responder.respond_with_error(error),
            };
            result.log_err();
        })
        .detach();
    }

    fn open_session_id(&self, session_id: &acp::SessionId, cx: &App) -> Option<ThreadId> {
        self.directory
            .read(cx)
            .thread_id(session_id, cx)
            .filter(|thread_id| self.open_sessions.contains_key(thread_id))
    }

    /// Starts a turn when the Thread is idle. Otherwise the message waits in the Thread's queue,
    /// like a message sent from the agent panel while the Thread runs.
    fn prompt(
        &mut self,
        request: acp::PromptRequest,
        responder: v1::Responder<acp::PromptResponse>,
        cx: &mut Context<Self>,
    ) {
        let Some(thread_id) = self.open_session_id(&request.session_id, cx) else {
            responder.respond_with_error(not_open_error()).log_err();
            return;
        };
        let content = match request
            .prompt
            .into_iter()
            .map(acp_thread::content::from_v1)
            .collect::<anyhow::Result<Vec<_>>>()
        {
            Ok(content) if !content.is_empty() => content,
            Ok(_) => {
                responder
                    .respond_with_error(RpcError::invalid_params().data("the prompt is empty"))
                    .log_err();
                return;
            }
            Err(error) => {
                responder
                    .respond_with_error(RpcError::invalid_params().data(error.to_string()))
                    .log_err();
                return;
            }
        };
        let prompt_id = self.next_prompt_id;
        self.next_prompt_id += 1;
        let Some(open_session) = self.open_sessions.get_mut(&thread_id) else {
            return;
        };
        let thread = open_session.thread.clone();

        if thread.read(cx).status() != acp_thread::ThreadStatus::Idle {
            let entry_id = thread.update(cx, |thread, cx| {
                thread.update_message_queue(cx, |queue| queue.enqueue(content, Vec::new()))
            });
            let mut meta = acp::Meta::new();
            meta.insert(
                "zed".into(),
                json!({ "queuedMessageId": entry_id.to_u64() }),
            );
            responder
                .respond(acp::PromptResponse::new(acp::StopReason::EndTurn).meta(meta))
                .log_err();
            return;
        }

        let submission = thread.update(cx, |thread, cx| {
            // Sending is engaging with the Thread again, so a queue paused by a stop resumes.
            thread.update_message_queue(cx, MessageQueue::resume);
            thread.send_message(content, cx)
        });
        open_session.pending_prompts.push(PendingPrompt {
            id: prompt_id,
            responder,
        });
        cx.spawn(async move |this, cx| {
            if let Err(error) = submission.await {
                this.update(cx, |this, _| {
                    this.prompt_failed(thread_id, prompt_id, error)
                })
                .ok();
            }
        })
        .detach();
    }

    fn prompt_failed(&mut self, thread_id: ThreadId, prompt_id: usize, error: anyhow::Error) {
        let Some(open_session) = self.open_sessions.get_mut(&thread_id) else {
            return;
        };
        let Some(index) = open_session
            .pending_prompts
            .iter()
            .position(|prompt| prompt.id == prompt_id)
        else {
            return;
        };
        let prompt = open_session.pending_prompts.remove(index);
        prompt
            .responder
            .respond_with_error(RpcError::new(
                ErrorCode::INTERNAL_ERROR,
                format!("{error:#}"),
            ))
            .log_err();
    }

    /// Stops the Thread like the agent panel's Stop button, which also holds back its queue.
    fn cancel(&mut self, session_id: &acp::SessionId, cx: &mut Context<Self>) {
        let Some(thread_id) = self.open_session_id(session_id, cx) else {
            return;
        };
        let Some(open_session) = self.open_sessions.get(&thread_id) else {
            return;
        };
        let cancel = open_session.thread.update(cx, |thread, cx| {
            thread.update_message_queue(cx, MessageQueue::pause);
            thread.cancel(cx)
        });
        cancel.detach_and_log_err(cx);
    }

    /// Starts sending the Thread's updates to the device, after replaying its history.
    fn attach(&mut self, thread_id: ThreadId, opened: OpenedThread, cx: &mut Context<Self>) {
        let OpenedThread {
            agent,
            thread,
            connection_store: _connection_store,
        } = opened;
        let session_id = session_id(thread_id);

        if let Some(open_session) = self.open_sessions.get_mut(&thread_id) {
            // Loading a session the device already has open replays it again, for example
            // after the device lost its copy.
            let updates = open_session.mirror.replay(open_session.thread.read(cx), cx);
            self.send_updates(&session_id, updates);
            return;
        }

        let held = HostThreads::global(cx).update(cx, |host_threads, cx| {
            host_threads.open_for_device(thread_id, agent, thread.clone(), cx)
        });
        if !held {
            log::error!("the Host couldn't hold Thread {thread_id:?} for a Paired Device");
        }

        let mut mirror = ThreadMirror::default();
        let updates = mirror.replay(thread.read(cx), cx);
        self.send_updates(&session_id, updates);
        if let Some(title) = thread.read(cx).title() {
            self.send_title(&session_id, title.to_string());
        }

        let subscriptions = [
            cx.subscribe(&thread, move |this, thread, event, cx| {
                this.thread_event(thread_id, &thread, event, cx);
            }),
            // Plan changes notify without an event.
            cx.observe(&thread, move |this, thread, cx| {
                this.plan_changed(thread_id, &thread, cx);
            }),
        ];
        let pending_requests = thread
            .read(cx)
            .pending_permission_requests()
            .map(|request| request.id)
            .collect::<Vec<_>>();
        self.open_sessions.insert(
            thread_id,
            OpenSession {
                thread: thread.clone(),
                mirror,
                pending_prompts: Vec::new(),
                permission_prompts: HashMap::default(),
                subagents: HashMap::default(),
                _subscriptions: subscriptions,
            },
        );
        self.send_message_queue(thread_id, cx);
        for request_id in pending_requests {
            self.ask_for_permission(thread_id, &thread, request_id, cx);
        }
        self.watch_subagents(thread_id, &thread, cx);
    }

    fn plan_changed(&mut self, thread_id: ThreadId, thread: &Entity<AcpThread>, cx: &App) {
        let Some(open_session) = self.open_sessions.get_mut(&thread_id) else {
            return;
        };
        if let Some(update) = open_session.mirror.plan_updated(thread.read(cx)) {
            self.send_updates(&session_id(thread_id), vec![update]);
        }
    }

    fn watch_subagents(
        &mut self,
        thread_id: ThreadId,
        thread: &Entity<AcpThread>,
        cx: &mut Context<Self>,
    ) {
        let subagents = thread.read(cx).subagents().cloned().collect::<Vec<_>>();
        for subagent in subagents {
            self.watch_subagent(thread_id, subagent, cx);
        }
    }

    /// Asks the device the permission requests of a subagent of the Thread, now and as they come.
    fn watch_subagent(
        &mut self,
        thread_id: ThreadId,
        subagent: Entity<AcpThread>,
        cx: &mut Context<Self>,
    ) {
        let Some(open_session) = self.open_sessions.get_mut(&thread_id) else {
            return;
        };
        if open_session.subagents.contains_key(&subagent.entity_id()) {
            return;
        }
        let subscription = cx.subscribe(&subagent, move |this, subagent, event, cx| match event {
            AcpThreadEvent::ToolAuthorizationRequested(request_id) => {
                this.ask_for_permission(thread_id, &subagent, *request_id, cx)
            }
            AcpThreadEvent::ToolAuthorizationReceived(request_id) => {
                this.withdraw_permission(thread_id, *request_id)
            }
            AcpThreadEvent::SubagentSpawned(session_id) => {
                if let Some(child) = subagent.read(cx).subagent(session_id).cloned() {
                    this.watch_subagent(thread_id, child, cx);
                }
            }
            _ => {}
        });
        open_session
            .subagents
            .insert(subagent.entity_id(), subscription);
        let pending_requests = subagent
            .read(cx)
            .pending_permission_requests()
            .map(|request| request.id)
            .collect::<Vec<_>>();
        for request_id in pending_requests {
            self.ask_for_permission(thread_id, &subagent, request_id, cx);
        }
        self.watch_subagents(thread_id, &subagent, cx);
    }

    fn send_message_queue(&self, thread_id: ThreadId, cx: &App) {
        let Some(open_session) = self.open_sessions.get(&thread_id) else {
            return;
        };
        let queue = open_session.thread.read(cx).message_queue();
        let messages = queue
            .iter()
            .map(|entry| QueuedMessage {
                id: entry.id.to_u64(),
                content: entry
                    .content
                    .iter()
                    .cloned()
                    .filter_map(|block| acp_thread::content::to_v1(block).log_err())
                    .collect(),
            })
            .collect();
        self.connection
            .send_notification(MessageQueueNotification {
                session_id: session_id(thread_id),
                messages,
                paused: queue.is_paused(),
            })
            .log_err();
    }

    /// Sends the device a permission request of the Thread, or of one of its subagents, and
    /// applies its answer.
    fn ask_for_permission(
        &mut self,
        thread_id: ThreadId,
        asking_thread: &Entity<AcpThread>,
        request_id: PermissionRequestId,
        cx: &mut Context<Self>,
    ) {
        let Some(open_session) = self.open_sessions.get_mut(&thread_id) else {
            return;
        };
        if open_session.permission_prompts.contains_key(&request_id) {
            return;
        }
        let asking = asking_thread.read(cx);
        let Some(mut request) = asking.permission_request(request_id).and_then(|request| {
            permissions::device_request(session_id(thread_id), asking, request, cx)
        }) else {
            return;
        };
        if *asking_thread != open_session.thread
            && let Some(zed) = request.meta.as_mut().and_then(|meta| meta.get_mut("zed"))
        {
            let title = asking.title().map(|title| title.to_string());
            zed["subagent"] = json!({ "title": title });
        }
        let tool_call_id = request.tool_call.tool_call_id.clone();
        let response = self.connection.send_request(request).block_task();
        let (withdraw_tx, withdraw_rx) = oneshot::channel();
        open_session.permission_prompts.insert(
            request_id,
            PermissionPrompt {
                thread: asking_thread.downgrade(),
                tool_call_id,
                _withdraw: withdraw_tx,
            },
        );
        cx.spawn(async move |this, cx| {
            // Dropping the response future when the request is withdrawn cancels it on the device.
            let response = match futures::future::select(pin!(response), withdraw_rx).await {
                futures::future::Either::Left((response, _)) => response,
                futures::future::Either::Right(_) => return,
            };
            this.update(cx, |this, cx| {
                this.permission_answered(thread_id, request_id, response, cx)
            })
            .ok();
        })
        .detach();
    }

    fn permission_answered(
        &mut self,
        thread_id: ThreadId,
        request_id: PermissionRequestId,
        response: Result<acp::RequestPermissionResponse, RpcError>,
        cx: &mut Context<Self>,
    ) {
        let Some(open_session) = self.open_sessions.get_mut(&thread_id) else {
            return;
        };
        let Some(prompt) = open_session.permission_prompts.remove(&request_id) else {
            return;
        };
        match response {
            Ok(response) => match response.outcome {
                acp::RequestPermissionOutcome::Selected(selected) => {
                    prompt
                        .thread
                        .update(cx, |thread, cx| {
                            permissions::answer(thread, request_id, &selected.option_id, cx)
                        })
                        .log_err();
                }
                // The device dismissed the prompt without answering, so it stays open for the
                // other screens.
                _ => {}
            },
            Err(error) => {
                log::debug!("A Paired Device didn't answer a permission request: {error:?}")
            }
        }
    }

    fn withdraw_permission(&mut self, thread_id: ThreadId, request_id: PermissionRequestId) {
        let Some(open_session) = self.open_sessions.get_mut(&thread_id) else {
            return;
        };
        let Some(prompt) = open_session.permission_prompts.remove(&request_id) else {
            return;
        };
        // Tell the device before its request is cancelled, so it knows why.
        self.connection
            .send_notification(PermissionWithdrawnNotification {
                session_id: session_id(thread_id),
                tool_call_id: prompt.tool_call_id.clone(),
                request_id: permissions::request_id_string(request_id),
            })
            .log_err();
        drop(prompt);
    }

    /// Answers the device's prompts once the turn they started ends.
    fn turn_ended(&mut self, thread_id: ThreadId, stop_reason: Option<&acp_v2::StopReason>) {
        let Some(open_session) = self.open_sessions.get_mut(&thread_id) else {
            return;
        };
        for prompt in open_session.pending_prompts.drain(..) {
            let result = match stop_reason {
                Some(acp_v2::StopReason::Error(_)) => {
                    prompt.responder.respond_with_error(RpcError::new(
                        ErrorCode::INTERNAL_ERROR,
                        "The agent stopped because of an error.",
                    ))
                }
                stop_reason => prompt
                    .responder
                    .respond(acp::PromptResponse::new(stop_reason_to_v1(stop_reason))),
            };
            result.log_err();
        }
    }

    fn thread_event(
        &mut self,
        thread_id: ThreadId,
        thread: &Entity<AcpThread>,
        event: &AcpThreadEvent,
        cx: &mut Context<Self>,
    ) {
        let Some(open_session) = self.open_sessions.get_mut(&thread_id) else {
            return;
        };
        let session_id = session_id(thread_id);
        let updates = match event {
            AcpThreadEvent::NewEntry => {
                let thread = thread.read(cx);
                let Some(index) = thread.entries().len().checked_sub(1) else {
                    return;
                };
                open_session.mirror.entry_updated(thread, index, cx)
            }
            AcpThreadEvent::EntryUpdated(index) => {
                open_session
                    .mirror
                    .entry_updated(thread.read(cx), *index, cx)
            }
            AcpThreadEvent::EntriesRemoved(range) => {
                open_session.mirror.entries_removed(range.clone());
                return;
            }
            AcpThreadEvent::TitleUpdated => {
                if let Some(title) = thread.read(cx).title() {
                    self.send_title(&session_id, title.to_string());
                }
                return;
            }
            AcpThreadEvent::MessageQueueUpdated => {
                self.send_message_queue(thread_id, cx);
                return;
            }
            AcpThreadEvent::ToolAuthorizationRequested(request_id) => {
                self.ask_for_permission(thread_id, thread, *request_id, cx);
                return;
            }
            AcpThreadEvent::SubagentSpawned(subagent_session_id) => {
                if let Some(subagent) = thread.read(cx).subagent(subagent_session_id).cloned() {
                    self.watch_subagent(thread_id, subagent, cx);
                }
                return;
            }
            // Every screen sees the same requests. Whichever answered, or if the agent took the
            // request back, the others stop showing it.
            AcpThreadEvent::ToolAuthorizationReceived(request_id) => {
                self.withdraw_permission(thread_id, *request_id);
                return;
            }
            AcpThreadEvent::Stopped { stop_reason, .. } => {
                self.turn_ended(thread_id, stop_reason.as_ref());
                return;
            }
            _ => return,
        };
        self.send_updates(&session_id, updates);
    }

    fn send_updates(&self, session_id: &acp::SessionId, updates: Vec<acp::SessionUpdate>) {
        for update in updates {
            self.connection
                .send_notification(acp::SessionNotification::new(session_id.clone(), update))
                .log_err();
        }
    }

    fn send_title(&self, session_id: &acp::SessionId, title: String) {
        self.send_updates(
            session_id,
            vec![acp::SessionUpdate::SessionInfoUpdate(
                acp::SessionInfoUpdate::new().title(title),
            )],
        );
    }

    fn changed_files(
        &self,
        request: &ChangedFilesRequest,
        cx: &App,
    ) -> Result<Vec<ChangedFile>, OpenThreadError> {
        let directory = self.directory.read(cx);
        let thread_id = directory
            .thread_id(&request.session_id, cx)
            .ok_or(OpenThreadError::NotFound)?;
        let thread = self
            .open_sessions
            .get(&thread_id)
            .map(|open_session| open_session.thread.clone())
            .or_else(|| directory.live_thread_by_id(thread_id, cx));
        // Edits are tracked only while a Thread is loaded, so one that isn't has changed
        // nothing anyone still has to review.
        let Some(thread) = thread else {
            return Ok(Vec::new());
        };
        let thread = thread.read(cx);
        let project = thread.project().read(cx);
        let mut files = thread
            .action_log()
            .read(cx)
            .changed_buffers(cx)
            .filter_map(|(buffer, diff)| {
                let file = File::from_dyn(buffer.read(cx).file())?;
                let project_path = ProjectPath {
                    worktree_id: file.worktree_id(cx),
                    path: file.path.clone(),
                };
                let path = project.absolute_path(&project_path, cx)?;
                let DiffStats {
                    lines_added,
                    lines_removed,
                } = DiffStats::single_file(diff.read(cx));
                Some(ChangedFile {
                    path,
                    lines_added,
                    lines_removed,
                })
            })
            .collect::<Vec<_>>();
        files.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(files)
    }
}

/// Opens a loaded or started Thread on the device, and returns the Thread's configuration
/// options for the response. `None` when the device disconnected meanwhile.
async fn attach(
    this: WeakEntity<DeviceSessions>,
    thread_id: ThreadId,
    opened: OpenedThread,
    cx: &mut AsyncApp,
) -> Option<Vec<acp::SessionConfigOption>> {
    let thread = opened.thread.clone();
    this.update(cx, |this, cx| this.attach(thread_id, opened, cx))
        .ok()?;
    Some(
        cx.update(|cx| session_config::config_options(&thread, cx))
            .await,
    )
}

fn not_found_error() -> RpcError {
    OpenThreadError::NotFound.to_rpc_error()
}

fn not_open_error() -> RpcError {
    RpcError::new(
        ErrorCode::RESOURCE_NOT_FOUND,
        "Load this Thread with session/load first.",
    )
}

fn stop_reason_to_v1(stop_reason: Option<&acp_v2::StopReason>) -> acp::StopReason {
    match stop_reason {
        Some(acp_v2::StopReason::MaxTokens) => acp::StopReason::MaxTokens,
        Some(acp_v2::StopReason::MaxTurnRequests) => acp::StopReason::MaxTurnRequests,
        Some(acp_v2::StopReason::Refusal) => acp::StopReason::Refusal,
        Some(acp_v2::StopReason::Cancelled) => acp::StopReason::Cancelled,
        _ => acp::StopReason::EndTurn,
    }
}

fn close_for_device(thread_ids: Vec<ThreadId>, cx: &mut App) {
    let Some(host_threads) = HostThreads::try_global(cx) else {
        return;
    };
    host_threads.update(cx, |host_threads, cx| {
        for thread_id in thread_ids {
            host_threads.close_for_device(thread_id, cx);
        }
    });
}
