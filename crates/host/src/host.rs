//! The Host: a headless relay that runs agents and keeps their Threads going
//! while clients Attach and Detach (ADR 0012).
//!
//! Toward each agent the Host is an ACP v2 client, and toward each Attached
//! client it acts as that agent. It relays traffic verbatim, so fields and
//! `_meta` it doesn't know survive in both directions. `_zed/` methods are
//! the Host's own; it never passes them to an agent.
//!
//! The Host records every session update, so a Thread keeps going when its
//! clients go away, and any client can Attach later and catch up: the Host
//! answers session list and the resume of a Thread it knows from its record,
//! without the agent. Closing a session or dropping a connection only
//! Detaches; only Stop (`session/cancel`) ends a turn.
//!
//! Records are saved, so they outlive the Host process. An agent process
//! runs only while it's needed: a request that needs the agent starts it
//! with the launch the Thread was created with and resumes the session.
//!
//! A subagent's (child session's) traffic belongs to its root Thread: it goes
//! to the root Thread's Attached clients and into its record.

mod agent_process;
mod agent_sessions;
mod held_prompts;
mod host_id;
#[cfg(test)]
mod host_tests;
mod lifecycle;
mod main_checkouts;
mod message_queue;
mod notices;
mod pull_requests;
mod records;
mod restart;
mod thread_list;
mod thread_log;
mod usage_limit;
mod watch_wake_ups;
pub mod zed_meta;

pub use agent_process::{AgentId, AgentLauncher, AgentProcess, LaunchDescription};
pub use agent_sessions::AGENT_IDLE_TIMEOUT;
pub use claude_limits::CLAUDE_AGENT_ID;
pub use held_prompts::{PROMPT_EXPIRY, PermissionWithdrawnNotification};
pub use host_id::{HostId, host_id_from_initialize_response};
pub use lifecycle::{ExitReason, ExitRules, IDLE_TIMEOUT, UNATTENDED_TIMEOUT};
pub use message_queue::{
    EDIT_QUEUED_MESSAGE_METHOD, EditQueuedMessageRequest, MESSAGE_QUEUE_METHOD,
    MessageQueueNotification, MessageQueueResponse, QueuedMessage, REMOVE_QUEUED_MESSAGE_METHOD,
    RESUME_MESSAGE_QUEUE_METHOD, RemoveQueuedMessageRequest, ResumeMessageQueueRequest,
    SIGNED_IN_METHOD,
};
pub use notices::{HostNotice, HostNoticeNotification};
pub use pull_requests::{
    LINK_PULL_REQUEST_METHOD, LinkPullRequestRequest, LinkSource, LinkedPullRequest,
    PullRequestRef, SET_WAKE_ON_FAILED_CHECKS_METHOD, SET_WATCH_METHOD,
    SetWakeOnFailedChecksRequest, SetWatchRequest, SetWatchResponse, THREAD_GITHUB_METHOD,
    ThreadFolder, ThreadGitHub, ThreadGitHubRequest, UNLINK_PULL_REQUEST_METHOD,
    UnlinkPullRequestRequest, Watch, WatchMovedFrom,
};
pub use records::{
    ARCHIVE_THREAD_METHOD, ArchiveThreadRequest, RENAME_THREAD_METHOD, RenameThreadRequest,
    ThreadRecordNotification, ThreadRecordResponse,
};
pub use restart::{
    HostVersion, RESTART_WHEN_IDLE_METHOD, RestartWhenIdleRequest, RestartWhenIdleResponse,
};
pub use thread_list::{
    ListedThread, ListedThreadDetails, ListedThreadMeta, ThreadRemovedNotification,
};
pub use thread_log::{
    HostThreadStatus, LAST_TURNS_REPLAY_CURSOR, TURN_REPLAY_CURSOR, ThreadStatusNotification,
};
pub use usage_limit::ClaudeUsageEndpoint;
pub use watch_wake_ups::{
    WATCH_WAKE_UP_METHOD, WatchEvent, WatchWakeUpOutcome, WatchWakeUpRequest, WatchWakeUpResponse,
};

use agent_client_protocol::{
    Agent, Client, ConnectTo, Dispatch, Error, ErrorCode, Handled, UntypedMessage,
    schema::ProtocolVersion,
    v2::{self, InitializeOutcome, Responder, schema as acp},
};
use agent_sessions::{IdleSince, LiveSession};
use collections::HashMap;
use futures::{
    FutureExt as _,
    channel::{mpsc, oneshot},
    future::{Either, Shared},
};
use held_prompts::HeldPrompt;
use lifecycle::{Activity, keeps_host_up};
use message_queue::AwaitingSignIn;
use parking_lot::{Mutex, MutexGuard};
use pull_requests::PullRequests;
use records::{LogEntry, Records, ThreadRecord};
use scheduler::{BackgroundExecutor, Instant, Task};
use serde_json::{Map, Value, json};
use std::{
    path::Path,
    sync::{Arc, Weak, atomic::AtomicBool},
};
use thread_log::{ReplayCursor, ThreadLog, announced_subagent};
use usage_limit::UsageLimit;

const ZED_EXTENSION_PREFIX: &str = "_zed/";
const CANCEL_REQUEST_METHOD: &str = "$/cancel_request";
const SESSION_UPDATE_METHOD: &str = "session/update";

#[derive(Clone)]
pub struct Host(Arc<HostInner>);

struct HostInner {
    executor: BackgroundExecutor,
    launcher: Arc<dyn AgentLauncher>,
    records: Records,
    created_at: Instant,
    continue_after_usage_limit: AtomicBool,
    state: Mutex<HostState>,
}

#[derive(Default)]
struct HostState {
    next_client_id: u64,
    next_agent_generation: AgentGeneration,
    next_thread_number: u64,
    /// Numbers held prompts and each time one is asked.
    next_prompt_id: u64,
    clients: HashMap<ClientId, AttachedClient>,
    /// Running agent processes, by generation. An agent can run in several
    /// processes at once, one per launch its Threads were created with.
    agents: HashMap<AgentGeneration, AgentSlot>,
    /// How each agent was last initialized, so a client can Attach and the
    /// Host can relaunch the agent without another client's `initialize`.
    initialized_agents: HashMap<AgentId, InitializedAgent>,
    threads: HashMap<ThreadKey, Thread>,
    /// Client requests waiting for an agent's answer, by the agent process
    /// and the id the Host gave them toward it, with the client and the
    /// client's own id. An elicitation scoped to one of them goes to that
    /// client, under the client's id.
    forwarded_requests: HashMap<(AgentGeneration, acp::RequestId), (ClientId, acp::RequestId)>,
    message_queues: HashMap<ThreadKey, message_queue::MessageQueue>,
    /// The root Thread of every subagent session an agent announced.
    subagent_roots: HashMap<ThreadKey, ThreadKey>,
    usage_endpoint: Option<Arc<ClaudeUsageEndpoint>>,
    /// Agent processes started and not ended yet.
    live_agents: usize,
    lifecycle_watchers: Vec<mpsc::UnboundedSender<()>>,
    notices: Vec<HostNotice>,
    version_source: Option<restart::VersionSource>,
    /// A client asked the Host to exit once no Thread is running or waiting.
    restart_requested: bool,
    handled_watch_events: watch_wake_ups::HandledWatchEvents,
    thread_list: thread_list::ThreadList,
    main_checkout_reads: main_checkouts::MainCheckoutReads,
    /// Sessions from before the Host that their agent is replaying to build
    /// their record, with the resumes that arrived meanwhile.
    building_records: HashMap<ThreadKey, Vec<agent_sessions::WaitingResume>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ClientId(u64);

/// One launch of an agent process. Later launches have greater generations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct AgentGeneration(u64);

struct AttachedClient {
    connection: v2::ConnectionTo<Client>,
    agent_id: AgentId,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ThreadKey {
    agent_id: AgentId,
    session_id: acp::SessionId,
}

#[derive(Default)]
struct Thread {
    /// Orders session list, and identifies the Thread's saved record.
    number: u64,
    attached: Vec<ClientId>,
    /// Set once the session was created or resumed through the Host. Only
    /// then does the Host answer for the Thread itself.
    record: Option<ThreadRecord>,
    log: ThreadLog,
    /// The agent process the session is live in, if any.
    session: Option<LiveSession>,
    /// Permission prompts and elicitations no screen has answered yet, the
    /// Thread's own and its subagents', oldest first.
    prompts: Vec<HeldPrompt>,
    sign_in: AwaitingSignIn,
    usage_limit: UsageLimit,
    pull_requests: PullRequests,
}

impl Thread {
    fn status_notification(&self, session_id: &acp::SessionId) -> ThreadStatusNotification {
        // Waiting for a person outranks waiting for a usage reset.
        if !self.prompts.is_empty() {
            return ThreadStatusNotification::new(
                session_id.clone(),
                HostThreadStatus::WaitingForYou,
            );
        }
        if self.sign_in.is_needed() {
            return ThreadStatusNotification::new(
                session_id.clone(),
                HostThreadStatus::NeedsSignIn,
            );
        }
        let mut notification = ThreadStatusNotification::new(session_id.clone(), self.log.status());
        self.usage_limit.apply_to(&mut notification);
        notification
    }
}

struct InitializedAgent {
    request: acp::InitializeRequest,
    response: Value,
}

type AgentStartup = Shared<Task<Result<Arc<RunningAgent>, Error>>>;

struct AgentSlot {
    agent_id: AgentId,
    /// The launch the process was started with, when the Host asked for one
    /// rather than resolving the current one.
    launch: Option<LaunchDescription>,
    startup: AgentStartup,
    idle: Option<IdleSince>,
}

impl AgentSlot {
    fn running(&self) -> Option<&Arc<RunningAgent>> {
        self.startup.peek()?.as_ref().ok()
    }

    fn launch(&self) -> Option<&LaunchDescription> {
        self.launch
            .as_ref()
            .or_else(|| self.running().map(|agent| &agent.launch))
    }
}

struct RunningAgent {
    agent_id: AgentId,
    generation: AgentGeneration,
    connection: v2::ConnectionTo<Agent>,
    initialize_response: Value,
    launch: LaunchDescription,
    /// Taking this stops the agent's connection and process.
    stop: Mutex<Option<oneshot::Sender<()>>>,
}

impl RunningAgent {
    fn stop(&self) {
        self.stop.lock().take();
    }
}

impl Host {
    /// Keeps records only in memory. `executor` comes from the caller, so
    /// that tests can run the Host on a test scheduler and `remote_server`
    /// on its own executor.
    pub fn new(executor: BackgroundExecutor, launcher: Arc<dyn AgentLauncher>) -> Self {
        Self::create(executor, launcher, Records::in_memory())
    }

    /// Saves records in the SQLite file at `database`, and restores the
    /// Threads saved there. They list as stopped until a client sends them
    /// a message.
    pub async fn open(
        executor: BackgroundExecutor,
        launcher: Arc<dyn AgentLauncher>,
        database: &Path,
    ) -> anyhow::Result<Self> {
        Self::with_records(executor, launcher, Records::open(database).await?)
    }

    fn with_records(
        executor: BackgroundExecutor,
        launcher: Arc<dyn AgentLauncher>,
        records: Records,
    ) -> anyhow::Result<Self> {
        let (agents, threads) = records.load()?;
        let message_queues = records.load_message_queues()?;
        let thread_github = records.load_thread_github()?;
        let watch_events = records.load_watch_events()?;
        let host = Self::create(executor, launcher, records);
        host.restore(agents, threads);
        host.restore_message_queues(message_queues);
        host.restore_thread_github(thread_github);
        host.restore_watch_events(watch_events);
        Ok(host)
    }

    fn create(
        executor: BackgroundExecutor,
        launcher: Arc<dyn AgentLauncher>,
        records: Records,
    ) -> Self {
        Self(Arc::new(HostInner {
            created_at: executor.now(),
            executor,
            launcher,
            records,
            continue_after_usage_limit: AtomicBool::new(true),
            state: Mutex::default(),
        }))
    }

    /// Serves one client until its connection closes, or until the returned
    /// task is dropped. A client names the agent it Attaches to in its
    /// `initialize` request, under `_meta.zed.agent`. A closed connection
    /// only Detaches the client: it never cancels anything.
    pub fn serve_client(&self, transport: impl ConnectTo<Agent> + 'static) -> Task<()> {
        let client_id = {
            let mut state = self.state();
            let client_id = ClientId(state.next_client_id);
            state.next_client_id += 1;
            client_id
        };
        let weak_host = Arc::downgrade(&self.0);
        let connection = Agent
            .v2()
            .name("zed-host")
            .on_receive_dispatch(
                async move |dispatch: v2::Dispatch, connection: v2::ConnectionTo<Client>| {
                    let Some(host) = Host::upgrade(&weak_host) else {
                        return Ok(Handled::No {
                            message: dispatch,
                            retry: false,
                        });
                    };
                    Ok(host.handle_client_dispatch(client_id, dispatch, connection))
                },
                agent_client_protocol::on_receive_dispatch!(),
            )
            .connect_to(transport);
        let detach = DetachOnDrop {
            host: Arc::downgrade(&self.0),
            client_id,
        };
        self.0.executor.spawn(async move {
            let _detach = detach;
            if let Err(error) = connection.await {
                log::info!("client connection ended: {error}");
            }
        })
    }

    fn upgrade(weak: &Weak<HostInner>) -> Option<Self> {
        weak.upgrade().map(Self)
    }

    fn state(&self) -> MutexGuard<'_, HostState> {
        self.0.state.lock()
    }

    fn handle_client_dispatch(
        &self,
        client_id: ClientId,
        dispatch: v2::Dispatch,
        connection: v2::ConnectionTo<Client>,
    ) -> Handled<v2::Dispatch> {
        let handled = match dispatch {
            Dispatch::Request(request, responder) => {
                if request.method() == "initialize" {
                    self.initialize_client(client_id, request, responder, connection);
                } else {
                    self.handle_client_request(client_id, request, responder);
                }
                Handled::Yes
            }
            Dispatch::Notification(notification) => {
                let stopped = self.stopped_thread(client_id, &notification);
                self.forward_client_notification(client_id, notification);
                if let Some(stopped) = stopped {
                    self.cancel_held_prompts(&stopped);
                }
                Handled::Yes
            }
            response @ Dispatch::Response(..) => Handled::No {
                message: response,
                retry: false,
            },
        };
        self.refresh_idle_agents();
        handled
    }

    fn initialize_client(
        &self,
        client_id: ClientId,
        request: UntypedMessage,
        responder: Responder,
        connection: v2::ConnectionTo<Client>,
    ) {
        if thread_list::is_thread_list_initialize(request.params()) {
            self.initialize_thread_list_client(client_id, responder, connection);
            return;
        }
        let Some(agent_id) = zed_meta::param(request.params(), zed_meta::AGENT)
            .and_then(Value::as_str)
            .map(AgentId::from)
        else {
            respond(
                responder,
                Err(Error::new(
                    ErrorCode::INVALID_PARAMS,
                    "Name the agent to Attach to under _meta.zed.agent",
                )),
            );
            return;
        };
        let initialize = match serde_json::from_value::<acp::InitializeRequest>(request.params) {
            Ok(initialize) => initialize,
            Err(error) => {
                respond(
                    responder,
                    Err(Error::invalid_params().data(error.to_string())),
                );
                return;
            }
        };
        let version = self.version();
        let host_id = self.id().clone();
        let startup = {
            let mut state = self.state();
            state.clients.insert(
                client_id,
                AttachedClient {
                    connection: connection.clone(),
                    agent_id: agent_id.clone(),
                },
            );
            // Attaching never starts an agent the Host has run before.
            if let Some(agent) = state.initialized_agents.get(&agent_id) {
                let response = restart::with_version(agent.response.clone(), version.as_ref());
                respond(responder, Ok(host_id::with_host_id(response, &host_id)));
                notices::send_notices(&connection, &state.notices);
                return;
            }
            self.agent_process(&mut state, &agent_id, None, Some(initialize))
        };
        let startup = match startup {
            Ok(startup) => startup,
            Err(error) => {
                respond(responder, Err(error));
                return;
            }
        };
        let weak_host = Arc::downgrade(&self.0);
        let client = connection.clone();
        let spawned = connection.spawn(async move {
            let response = startup.await.map(|agent| {
                let response =
                    restart::with_version(agent.initialize_response.clone(), version.as_ref());
                host_id::with_host_id(response, &host_id)
            });
            let initialized = response.is_ok();
            respond(responder, response);
            if let Some(host) = Host::upgrade(&weak_host) {
                if initialized {
                    notices::send_notices(&client, &host.state().notices);
                }
                host.refresh_idle_agents();
            }
            Ok(())
        });
        if let Err(error) = spawned {
            log::warn!("couldn't answer a client's initialize: {error}");
        }
    }

    /// The process that runs `agent_id` with `launch`, or with no launch the
    /// agent's newest process, starting one if none runs. A process is
    /// initialized with `initialize`, or else the `initialize` request the
    /// agent was last initialized with.
    fn agent_process(
        &self,
        state: &mut HostState,
        agent_id: &AgentId,
        launch: Option<&LaunchDescription>,
        initialize: Option<acp::InitializeRequest>,
    ) -> Result<AgentStartup, Error> {
        let running = state
            .agents
            .iter()
            .filter(|(_, slot)| &slot.agent_id == agent_id)
            .filter(|(_, slot)| launch.is_none_or(|launch| slot.launch() == Some(launch)))
            .max_by_key(|(generation, _)| **generation);
        if let Some((_, slot)) = running {
            return Ok(slot.startup.clone());
        }
        let initialize = initialize
            .or_else(|| {
                state
                    .initialized_agents
                    .get(agent_id)
                    .map(|agent| agent.request.clone())
            })
            .ok_or_else(|| {
                Error::internal_error().data(format!("{agent_id} was never initialized"))
            })?;
        let generation = state.next_agent_generation;
        state.next_agent_generation = AgentGeneration(generation.0 + 1);
        let startup = self
            .0
            .executor
            .spawn(start_agent(
                Arc::downgrade(&self.0),
                self.0.launcher.clone(),
                self.0.executor.clone(),
                agent_id.clone(),
                generation,
                launch.cloned(),
                initialize,
            ))
            .shared();
        state.agents.insert(
            generation,
            AgentSlot {
                agent_id: agent_id.clone(),
                launch: launch.cloned(),
                startup: startup.clone(),
                idle: None,
            },
        );
        Ok(startup)
    }

    fn agent_started(
        &self,
        agent_id: &AgentId,
        initialize: acp::InitializeRequest,
        response: &Value,
    ) {
        self.0.records.save_agent(agent_id, &initialize, response);
        self.state().initialized_agents.insert(
            agent_id.clone(),
            InitializedAgent {
                request: initialize,
                response: response.clone(),
            },
        );
    }

    fn activity(&self) -> Activity {
        let waiting_for_usage_reset = self.is_waiting_for_usage_reset();
        let state = self.state();
        Activity {
            attached: !state.clients.is_empty() || state.thread_list.has_clients(),
            working: waiting_for_usage_reset
                || state.starting_turns()
                || state.threads.iter().any(|(thread_key, thread)| {
                    keeps_host_up(thread.status_notification(&thread_key.session_id).status)
                }),
            restart_requested: state.restart_requested,
            live_agents: state.live_agents,
        }
    }

    /// Stops every agent process, as the Host exits. Their Threads stop once
    /// the processes have ended.
    fn stop_agents(&self) {
        let agents = std::mem::take(&mut self.state().agents);
        for slot in agents.values() {
            if let Some(agent) = slot.running() {
                agent.stop();
            }
        }
    }

    fn agent_process_started(&self) {
        let mut state = self.state();
        state.live_agents += 1;
        state.lifecycle_changed();
    }

    fn agent_process_ended(&self) {
        let mut state = self.state();
        state.live_agents = state.live_agents.saturating_sub(1);
        state.lifecycle_changed();
    }

    /// Forgets an agent process that stopped or failed to start. Its
    /// sessions are no longer live anywhere, and a Thread it was running
    /// shows as stopped.
    fn forget_agent(&self, generation: AgentGeneration) {
        let stopped = {
            let mut state = self.state();
            state.agents.remove(&generation);
            let mut stopped = Vec::new();
            let mut unanswerable = Vec::new();
            for (thread_key, thread) in &mut state.threads {
                if thread
                    .session
                    .as_ref()
                    .is_none_or(|session| session.generation != generation)
                {
                    continue;
                }
                thread.session = None;
                if !thread.prompts.is_empty() {
                    unanswerable.push(thread_key.clone());
                }
                if thread.log.stop() {
                    stopped.push((
                        thread_key.clone(),
                        thread.log.current_state(&thread_key.session_id),
                    ));
                }
            }
            // Nobody is left to take the answers.
            for thread_key in unanswerable {
                state.cancel_held_prompts(&thread_key, None);
            }
            stopped
                .into_iter()
                .map(|(thread_key, state_update)| {
                    let recipients = state.attached_clients(&thread_key);
                    (thread_key, state_update, recipients)
                })
                .collect::<Vec<_>>()
        };
        for (thread_key, state_update, recipients) in stopped {
            let session_id = &thread_key.session_id;
            for connection in recipients {
                let update = UntypedMessage {
                    method: SESSION_UPDATE_METHOD.into(),
                    params: state_update.clone(),
                };
                if let Err(error) = connection.send_notification(update) {
                    log::debug!("couldn't send a Thread's state: {error}");
                }
                if let Err(error) = connection.send_notification(ThreadStatusNotification::new(
                    session_id.clone(),
                    HostThreadStatus::Stopped,
                )) {
                    log::debug!("couldn't send a Thread's status: {error}");
                }
            }
            self.pause_message_queue_after_agent_exit(&thread_key);
        }
    }

    fn handle_client_request(
        &self,
        client_id: ClientId,
        request: UntypedMessage,
        responder: Responder,
    ) {
        if self.is_thread_list_client(client_id) {
            self.handle_thread_list_request(request, responder);
            return;
        }
        let Some(agent_id) = self
            .state()
            .clients
            .get(&client_id)
            .map(|client| client.agent_id.clone())
        else {
            respond(
                responder,
                Err(Error::internal_error().data("Initialize before anything else")),
            );
            return;
        };
        if request.method() == SIGNED_IN_METHOD {
            self.signed_in(&agent_id);
            respond(responder, Ok(json!({})));
            return;
        }
        if request.method().starts_with(ZED_EXTENSION_PREFIX) {
            let unhandled = self
                .handle_record_request(&agent_id, &request, responder)
                .and_then(|responder| {
                    self.handle_message_queue_request(&agent_id, &request, responder)
                })
                .and_then(|responder| {
                    self.handle_pull_request_request(&agent_id, &request, responder)
                })
                .and_then(|responder| {
                    self.handle_watch_wake_up_request(&agent_id, &request, responder)
                })
                .and_then(|responder| self.handle_restart_request(&request, responder));
            if let Some(responder) = unhandled {
                respond(responder, Err(Error::method_not_found()));
            }
            return;
        }
        let thread_key = session_id(request.params()).map(|session_id| ThreadKey {
            agent_id: agent_id.clone(),
            session_id,
        });
        match (request.method(), thread_key) {
            // The agent's own sessions include those from before the Host,
            // which resuming brings into the Host.
            ("session/list", _) if thread_list::asks_for_agent_sessions(request.params()) => {
                self.forward_client_request(client_id, &agent_id, None, request, responder)
            }
            ("session/list", _) => {
                let sessions = self.list_threads(&agent_id, request.params());
                respond(responder, Ok(sessions));
            }
            ("session/delete", Some(thread_key)) if self.has_record(&thread_key) => {
                self.delete_thread(client_id, thread_key, request, responder);
            }
            // Closing only Detaches this client. The Thread keeps running,
            // since only Stop ends a turn.
            ("session/close", Some(thread_key)) => {
                self.detach(client_id, &thread_key);
                respond(responder, Ok(json!({})));
            }
            ("session/prompt", Some(thread_key)) => {
                self.reset_automatic_continues(&thread_key);
                if let Some((request, responder)) =
                    self.send_or_queue_prompt(client_id, thread_key.clone(), request, responder)
                {
                    self.forward_client_request(
                        client_id,
                        &agent_id,
                        Some(thread_key),
                        request,
                        responder,
                    );
                }
            }
            ("session/resume", Some(thread_key)) => {
                if let Some(responder) =
                    self.resume_from_record(client_id, &thread_key, request.params(), responder)
                {
                    self.resume_from_agent(client_id, thread_key, request, responder);
                }
            }
            (_, thread_key) => {
                self.forward_client_request(client_id, &agent_id, thread_key, request, responder)
            }
        }
    }

    /// Attaches a client to a Thread the Host has a record of, replaying
    /// that record instead of asking the agent. Gives the responder back for
    /// a Thread the Host doesn't know.
    ///
    /// The replay and the Attach happen under one lock, and live updates are
    /// recorded and relayed under the same lock, so the client gets every
    /// update exactly once.
    fn resume_from_record(
        &self,
        client_id: ClientId,
        thread_key: &ThreadKey,
        params: &Value,
        responder: Responder,
    ) -> Option<Responder> {
        let mut state = self.state();
        let Some(connection) = state
            .clients
            .get(&client_id)
            .map(|client| client.connection.clone())
        else {
            respond(responder, Err(Error::internal_error()));
            return None;
        };
        let message_queue = state.message_queue_notification(thread_key);
        let Some(thread) = state
            .threads
            .get_mut(thread_key)
            .filter(|thread| thread.record.is_some())
        else {
            return Some(responder);
        };
        let cursor = match ReplayCursor::from_resume(params) {
            Ok(cursor) => cursor,
            Err(error) => {
                respond(responder, Err(error));
                return None;
            }
        };
        let session_id = &thread_key.session_id;
        let send_update = |params: Value| {
            let update = UntypedMessage {
                method: SESSION_UPDATE_METHOD.into(),
                params,
            };
            if let Err(error) = connection.send_notification(update) {
                log::debug!("couldn't replay to a client: {error}");
            }
        };

        let replayed_from_turn = cursor.map(|cursor| {
            let (from_turn, announcements, history) = thread.log.replay(cursor);
            for update in announcements.into_iter().chain(history.iter().cloned()) {
                send_update(update);
            }
            send_update(json!({
                "sessionId": session_id,
                "update": {"sessionUpdate": "replay_complete"},
            }));
            from_turn
        });
        for update in thread.log.snapshot(session_id) {
            send_update(update);
        }
        send_update(thread.log.current_state(session_id));
        if let Err(error) = connection.send_notification(thread.status_notification(session_id)) {
            log::debug!("couldn't send a Thread's status: {error}");
        }
        if let Err(error) = connection.send_notification(message_queue) {
            log::debug!("couldn't send a Thread's queue: {error}");
        }
        respond(
            responder,
            Ok(thread.log.resume_response(replayed_from_turn)),
        );
        if !thread.attached.contains(&client_id) {
            thread.attached.push(client_id);
        }
        state.ask_held_prompts(&self.0, thread_key, client_id);
        None
    }

    /// Sends a client's request to the agent process that runs its Thread,
    /// relaunching the agent and resuming the session if none does. Requests
    /// that aren't about a Thread the Host knows go to the agent's newest
    /// process.
    fn forward_client_request(
        &self,
        client_id: ClientId,
        agent_id: &AgentId,
        thread_key: Option<ThreadKey>,
        request: UntypedMessage,
        responder: Responder,
    ) {
        let target = match thread_key.as_ref().and_then(|key| self.thread_session(key)) {
            Some(target) => {
                if request.method() == "session/prompt"
                    && let Some(thread_key) = &thread_key
                {
                    self.record_interaction(thread_key);
                }
                target
            }
            None => {
                let mut state = self.state();
                self.agent_process(&mut state, agent_id, None, None)
            }
        };
        let startup = match target {
            Ok(startup) => startup,
            Err(error) => {
                respond(responder, Err(error));
                return;
            }
        };
        self.when_started(startup, move |host, agent| match agent {
            Ok(agent) => host.send_client_request(client_id, &agent, request, responder),
            Err(error) => respond(responder, Err(error)),
        });
    }

    /// Runs `then` with the started agent: right away if it's running, so
    /// requests keep their order, or once it has started.
    fn when_started(
        &self,
        startup: AgentStartup,
        then: impl FnOnce(&Host, Result<Arc<RunningAgent>, Error>) + Send + 'static,
    ) {
        if let Some(result) = startup.peek() {
            then(self, result.clone());
            return;
        }
        let weak_host = Arc::downgrade(&self.0);
        self.0
            .executor
            .spawn(async move {
                let result = startup.await;
                if let Some(host) = Host::upgrade(&weak_host) {
                    then(&host, result);
                    host.refresh_idle_agents();
                }
            })
            .detach();
    }

    fn send_client_request(
        &self,
        client_id: ClientId,
        agent: &Arc<RunningAgent>,
        mut request: UntypedMessage,
        responder: Responder,
    ) {
        let method = request.method().to_string();
        if method == "session/new" {
            match agent.launch.mcp_servers_for(&agent.initialize_response) {
                Ok(mcp_servers) => {
                    if let Some(params) = request.params.as_object_mut() {
                        params.insert("mcpServers".into(), mcp_servers);
                    }
                }
                Err(error) => {
                    respond(responder, Err(error.into()));
                    return;
                }
            }
        }
        let location = session_location(request.params());
        let zed_thread_id = records::zed_thread_id(request.params());
        let prompted_thread = session_id(request.params())
            .filter(|_| method == "session/prompt")
            .map(|session_id| ThreadKey {
                agent_id: agent.agent_id.clone(),
                session_id,
            });
        let prompt = (method == "session/prompt").then(|| request.params().clone());
        if let Some(thread_key) = &prompted_thread {
            self.thread_sent_message(thread_key);
        }

        let prepared = agent
            .connection
            .prepare_request(request)
            .forward_cancellation_from(responder.cancellation());
        let forwarded = (agent.generation, prepared.id().clone());
        self.state()
            .forwarded_requests
            .insert(forwarded.clone(), (client_id, responder.id().clone()));
        let weak_host = Arc::downgrade(&self.0);
        let registered = prepared.on_receiving_result({
            let forwarded = forwarded.clone();
            let agent = agent.clone();
            async move |result| {
                if let Some(host) = Host::upgrade(&weak_host) {
                    host.state().forwarded_requests.remove(&forwarded);
                    match (&result, prompt) {
                        (Err(error), Some(prompt)) => {
                            host.message_failed(&agent.agent_id, prompt, error)
                        }
                        (Ok(_), _) if method == "auth/login" => host.signed_in(&agent.agent_id),
                        _ => {}
                    }
                    if let Some(thread_key) = &prompted_thread {
                        host.prompt_answered(thread_key, result.is_ok());
                    }
                    if method == "session/new"
                        && let Ok(response) = &result
                        && let Some(session_id) = session_id(response)
                    {
                        let thread_key = ThreadKey {
                            agent_id: agent.agent_id.clone(),
                            session_id,
                        };
                        host.record_live_session(
                            thread_key.clone(),
                            location,
                            zed_thread_id,
                            &agent,
                            response,
                            client_id,
                        );
                        host.attach(client_id, &thread_key);
                    }
                    host.refresh_idle_agents();
                }
                respond(responder, result);
                Ok(())
            }
        });
        if let Err(error) = registered {
            self.state().forwarded_requests.remove(&forwarded);
            log::warn!("couldn't forward a client's request to its agent: {error}");
        }
    }

    fn forward_client_notification(&self, client_id: ClientId, notification: UntypedMessage) {
        // Cancelling a request reaches the agent through the forwarded
        // request itself, under the id the Host gave it.
        if notification.method() == CANCEL_REQUEST_METHOD
            || notification.method().starts_with(ZED_EXTENSION_PREFIX)
        {
            return;
        }
        let client_agent_id = self
            .state()
            .clients
            .get(&client_id)
            .map(|client| client.agent_id.clone());
        if notification.method() == "session/cancel"
            && let Some(session_id) = session_id(notification.params())
            && let Some(agent_id) = client_agent_id
        {
            self.cancel_usage_limit_wait(&ThreadKey {
                agent_id,
                session_id,
            });
        }
        self.pause_message_queue_on_stop(client_id, &notification);
        let target = {
            let state = self.state();
            let Some(client) = state.clients.get(&client_id) else {
                return;
            };
            let thread = session_id(notification.params()).and_then(|session_id| {
                state.threads.get(&ThreadKey {
                    agent_id: client.agent_id.clone(),
                    session_id,
                })
            });
            match thread.filter(|thread| thread.record.is_some()) {
                // Nothing runs a stopped Thread, so there's nothing to tell.
                Some(thread) => thread.session.as_ref().map(|session| session.ready.clone()),
                None => state
                    .agents
                    .iter()
                    .filter(|(_, slot)| slot.agent_id == client.agent_id)
                    .max_by_key(|(generation, _)| **generation)
                    .map(|(_, slot)| slot.startup.clone()),
            }
        };
        let Some(target) = target else {
            log::debug!(
                "dropped a {} notification: no agent runs it",
                notification.method()
            );
            return;
        };
        self.when_started(target, move |_, agent| match agent {
            Ok(agent) => {
                if let Err(error) = agent.connection.send_notification(notification) {
                    log::warn!(
                        "couldn't forward a notification to {}: {error}",
                        agent.agent_id
                    );
                }
            }
            Err(error) => log::debug!("dropped a notification: {error}"),
        });
    }

    fn attach(&self, client_id: ClientId, thread_key: &ThreadKey) {
        let mut state = self.state();
        if !state.clients.contains_key(&client_id) {
            return;
        }
        if let Some(thread) = state.threads.get_mut(thread_key)
            && !thread.attached.contains(&client_id)
        {
            thread.attached.push(client_id);
        }
    }

    fn detach(&self, client_id: ClientId, thread_key: &ThreadKey) {
        if let Some(thread) = self.state().threads.get_mut(thread_key) {
            thread.attached.retain(|attached| *attached != client_id);
            for prompt in &mut thread.prompts {
                prompt.withdraw_from(client_id);
            }
        }
    }

    fn detach_client(&self, client_id: ClientId) {
        {
            let mut state = self.state();
            state.clients.remove(&client_id);
            state.thread_list.remove_client(client_id);
            for thread in state.threads.values_mut() {
                thread.attached.retain(|attached| *attached != client_id);
                for prompt in &mut thread.prompts {
                    prompt.forget(client_id);
                }
            }
        }
        self.refresh_idle_agents();
    }

    fn handle_agent_dispatch(
        &self,
        agent_id: &AgentId,
        generation: AgentGeneration,
        dispatch: v2::Dispatch,
    ) -> Handled<v2::Dispatch> {
        let handled = match dispatch {
            Dispatch::Request(request, responder) => {
                self.relay_agent_request(agent_id, generation, request, responder);
                Handled::Yes
            }
            Dispatch::Notification(notification) => {
                if notification.method() != CANCEL_REQUEST_METHOD {
                    self.relay_agent_notification(agent_id, notification);
                }
                Handled::Yes
            }
            response @ Dispatch::Response(..) => Handled::No {
                message: response,
                retry: false,
            },
        };
        self.refresh_idle_agents();
        handled
    }

    /// Records a session update and relays it to the Thread's Attached
    /// clients. Recording and picking the recipients happen under the lock a
    /// replay holds, so a client that Attaches meanwhile gets the update
    /// either in its replay or live, never both.
    fn relay_agent_notification(&self, agent_id: &AgentId, notification: UntypedMessage) {
        let now = self.now_utc();
        let (recipients, status_change) = {
            let mut state = self.state();
            match session_id(notification.params()) {
                Some(session_id) => {
                    let thread_key = ThreadKey {
                        agent_id: agent_id.clone(),
                        session_id,
                    };
                    let root = state.root_of(&thread_key);
                    let mut status_change = None;
                    if notification.method() == SESSION_UPDATE_METHOD {
                        if let Some(subagent) = announced_subagent(notification.params()) {
                            state.subagent_roots.insert(
                                ThreadKey {
                                    agent_id: agent_id.clone(),
                                    session_id: subagent,
                                },
                                root.clone(),
                            );
                        }
                        let thread = state.thread_mut(root.clone());
                        let status = thread.status_notification(&root.session_id);
                        if root == thread_key {
                            thread.log.record(notification.params());
                        } else {
                            thread.log.record_subagent(notification.params());
                        }
                        self.0.records.append(
                            &root,
                            LogEntry::SessionUpdate,
                            notification.params(),
                            now,
                        );
                        if let Some(record) = &mut thread.record {
                            record.updated_at = now;
                        }
                        if root == thread_key {
                            self.track_usage_limit(&mut state, &thread_key, notification.params());
                        }
                        let thread = state.thread_mut(root.clone());
                        let new_status = thread.status_notification(&root.session_id);
                        if new_status != status {
                            status_change = Some(new_status);
                        }
                    }
                    (state.attached_clients(&root), status_change)
                }
                None => (state.clients_of(agent_id), None),
            }
        };
        for connection in recipients {
            if let Err(error) = connection.send_notification(notification.clone()) {
                log::debug!(
                    "couldn't relay {} to a client: {error}",
                    notification.method()
                );
            }
            if let Some(status_change) = &status_change
                && let Err(error) = connection.send_notification(status_change.clone())
            {
                log::debug!("couldn't send a Thread's status: {error}");
            }
        }
        if notification.method() == SESSION_UPDATE_METHOD
            && let Some(session_id) = session_id(notification.params())
        {
            let thread_key = ThreadKey {
                agent_id: agent_id.clone(),
                session_id,
            };
            self.message_queue_after_update(&thread_key, notification.params());
        }
    }

    fn relay_agent_request(
        &self,
        agent_id: &AgentId,
        generation: AgentGeneration,
        mut request: UntypedMessage,
        responder: Responder,
    ) {
        let recipient = {
            let mut state = self.state();
            if let Some(session_id) = session_id(request.params()) {
                let root = state.root_of(&ThreadKey {
                    agent_id: agent_id.clone(),
                    session_id,
                });
                if let Some(kind) = held_prompts::PromptKind::of(&request) {
                    state.hold_prompt(&self.0, root, kind, request, responder);
                    return;
                }
                state.attached_clients(&root).into_iter().next()
            } else if let Some(request_id) = request
                .params()
                .get("requestId")
                .and_then(|id| serde_json::from_value::<acp::RequestId>(id.clone()).ok())
            {
                // Scoped to a client's request: it goes to that client, which
                // knows the request by its own id.
                state
                    .forwarded_requests
                    .get(&(generation, request_id))
                    .and_then(|(client_id, client_request_id)| {
                        let connection = state.clients.get(client_id)?.connection.clone();
                        let client_request_id = serde_json::to_value(client_request_id).ok()?;
                        request
                            .params
                            .as_object_mut()?
                            .insert("requestId".into(), client_request_id);
                        Some(connection)
                    })
            } else {
                state.clients_of(agent_id).into_iter().next()
            }
        };
        let Some(connection) = recipient else {
            respond(
                responder,
                Err(Error::internal_error().data("No client is Attached to answer")),
            );
            return;
        };
        let registered = connection
            .prepare_request(request)
            .forward_cancellation_from(responder.cancellation())
            .on_receiving_result(async move |result| {
                respond(responder, result);
                Ok(())
            });
        if let Err(error) = registered {
            log::warn!("couldn't relay an agent's request to a client: {error}");
        }
    }
}

impl HostState {
    /// Runs after anything that may change whether the Host may exit, which
    /// every change of a Thread's status goes through.
    fn lifecycle_changed(&mut self) {
        self.lifecycle_watchers
            .retain(|watcher| watcher.unbounded_send(()).is_ok());
        self.send_thread_list_changes();
    }

    /// The Thread a session's traffic belongs to: its own, or for a
    /// subagent, its root Thread's.
    fn root_of(&self, thread_key: &ThreadKey) -> ThreadKey {
        self.subagent_roots
            .get(thread_key)
            .unwrap_or(thread_key)
            .clone()
    }

    fn thread_status(&self, thread_key: &ThreadKey) -> Option<ThreadStatusNotification> {
        Some(
            self.threads
                .get(thread_key)?
                .status_notification(&thread_key.session_id),
        )
    }

    /// Tells the Thread's Attached clients its status, if it changed from
    /// `before`.
    fn send_status_if_changed(
        &self,
        thread_key: &ThreadKey,
        before: Option<ThreadStatusNotification>,
    ) {
        let Some(notification) = self.thread_status(thread_key) else {
            return;
        };
        if before.as_ref() == Some(&notification) {
            return;
        }
        for connection in self.attached_clients(thread_key) {
            if let Err(error) = connection.send_notification(notification.clone()) {
                log::debug!("couldn't send a Thread's status: {error}");
            }
        }
    }

    fn thread_mut(&mut self, thread_key: ThreadKey) -> &mut Thread {
        let next_thread_number = &mut self.next_thread_number;
        self.threads.entry(thread_key).or_insert_with(|| {
            *next_thread_number += 1;
            Thread {
                number: *next_thread_number,
                ..Thread::default()
            }
        })
    }

    fn attached_clients(&self, thread_key: &ThreadKey) -> Vec<v2::ConnectionTo<Client>> {
        self.threads
            .get(thread_key)
            .into_iter()
            .flat_map(|thread| &thread.attached)
            .filter_map(|client_id| Some(self.clients.get(client_id)?.connection.clone()))
            .collect()
    }

    fn clients_of(&self, agent_id: &AgentId) -> Vec<v2::ConnectionTo<Client>> {
        let mut clients = self
            .clients
            .iter()
            .filter(|(_, client)| &client.agent_id == agent_id)
            .collect::<Vec<_>>();
        clients.sort_by_key(|(client_id, _)| client_id.0);
        clients
            .into_iter()
            .map(|(_, client)| client.connection.clone())
            .collect()
    }
}

/// Starts an agent process with `launch`, or with no launch the one the
/// launcher resolves from this computer's settings.
async fn start_agent(
    weak_host: Weak<HostInner>,
    launcher: Arc<dyn AgentLauncher>,
    executor: BackgroundExecutor,
    agent_id: AgentId,
    generation: AgentGeneration,
    launch: Option<LaunchDescription>,
    initialize: acp::InitializeRequest,
) -> Result<Arc<RunningAgent>, Error> {
    let result = async {
        let launch = match launch {
            Some(launch) => launch,
            None => launcher.resolve(&agent_id).await.map_err(|error| {
                Error::internal_error().data(format!(
                    "Couldn't resolve how to start {agent_id}: {error:#}"
                ))
            })?,
        };
        let AgentProcess {
            transport,
            keep_alive,
        } = launcher.start(&launch).map_err(|error| {
            Error::internal_error().data(format!("Couldn't start {agent_id}: {error:#}"))
        })?;

        let (connection_sender, connection) = oneshot::channel();
        let (stop, stopped) = oneshot::channel::<()>();
        if let Some(host) = Host::upgrade(&weak_host) {
            host.agent_process_started();
        }
        executor
            .spawn({
                let weak_host = weak_host.clone();
                let agent_id = agent_id.clone();
                async move {
                    let connection = Client
                        .v2()
                        .name("zed-host")
                        .on_receive_dispatch(
                            {
                                let weak_host = weak_host.clone();
                                let agent_id = agent_id.clone();
                                async move |dispatch: v2::Dispatch,
                                            _connection: v2::ConnectionTo<Agent>| {
                                    let Some(host) = Host::upgrade(&weak_host) else {
                                        return Ok(Handled::No {
                                            message: dispatch,
                                            retry: false,
                                        });
                                    };
                                    Ok(host.handle_agent_dispatch(&agent_id, generation, dispatch))
                                }
                            },
                            agent_client_protocol::on_receive_dispatch!(),
                        )
                        .connect_with(transport, async move |connection| {
                            connection_sender
                                .send(connection.clone())
                                .map_err(|_| Error::internal_error())?;
                            connection.incoming_closed().await;
                            Ok(())
                        });
                    match futures::future::select(Box::pin(connection), stopped).await {
                        Either::Left((Err(error), _)) => {
                            log::warn!("{agent_id} connection ended: {error}");
                        }
                        Either::Left((Ok(()), _)) => log::info!("{agent_id} exited"),
                        Either::Right(_) => log::info!("stopped {agent_id}"),
                    }
                    drop(keep_alive);
                    if let Some(host) = Host::upgrade(&weak_host) {
                        host.forget_agent(generation);
                        host.agent_process_ended();
                    }
                }
            })
            .detach();

        let connection = connection.await.map_err(|_| {
            Error::internal_error().data(format!("{agent_id} closed its connection while starting"))
        })?;
        let response = match connection
            .send_initialize(initialize.clone())
            .block_task()
            .await
        {
            Ok(InitializeOutcome::Initialized(response)) => *response,
            Ok(InitializeOutcome::LowerVersion(_)) => return Err(v1_only_agent(&agent_id)),
            Err(error) if is_v1_only(&error) => return Err(v1_only_agent(&agent_id)),
            Err(error) => return Err(error),
            Ok(outcome) => {
                return Err(Error::internal_error().data(format!(
                    "{agent_id} answered initialize unexpectedly: {outcome:?}"
                )));
            }
        };
        let initialize_response = serde_json::to_value(response)?;
        if let Some(host) = Host::upgrade(&weak_host) {
            host.agent_started(&agent_id, initialize, &initialize_response);
        }
        Ok(Arc::new(RunningAgent {
            agent_id: agent_id.clone(),
            generation,
            connection,
            initialize_response,
            launch,
            stop: Mutex::new(Some(stop)),
        }))
    }
    .await;
    if let Some(host) = Host::upgrade(&weak_host) {
        if let Err(error) = &result {
            log::warn!("couldn't start {agent_id}: {error}");
            host.forget_agent(generation);
        }
    }
    result
}

/// The same error a v2-only agent gives a v1 client, so that a client which
/// falls back to launching v1 agents itself does so.
fn v1_only_agent(agent_id: &AgentId) -> Error {
    let mut error = Error::from(acp::Error::unsupported_protocol_version(
        ProtocolVersion::V2,
        &[ProtocolVersion::V1],
    ));
    error.message =
        format!("{agent_id} speaks only ACP v1, and the Host runs only agents that speak ACP v2");
    error
}

fn is_v1_only(error: &Error) -> bool {
    if error.code != ErrorCode::from(-32022) {
        return false;
    }
    let Some(supported) = error
        .data
        .as_ref()
        .and_then(|data| data.get("supported"))
        .and_then(Value::as_array)
    else {
        return false;
    };
    supported.iter().any(|version| version.as_u64() == Some(1))
        && !supported.iter().any(|version| version.as_u64() == Some(2))
}

/// The `cwd` and `additionalDirectories` of a `session/new` or
/// `session/resume` request, as session list reports them.
fn session_location(params: &Value) -> Map<String, Value> {
    ["cwd", "additionalDirectories"]
        .into_iter()
        .filter_map(|field| Some((field.to_string(), params.get(field)?.clone())))
        .collect()
}

fn session_id(params: &Value) -> Option<acp::SessionId> {
    params
        .get("sessionId")
        .and_then(Value::as_str)
        .map(|session_id| acp::SessionId::new(session_id))
}

/// Detaches a client when its connection ends or the Host stops serving it.
struct DetachOnDrop {
    host: Weak<HostInner>,
    client_id: ClientId,
}

impl Drop for DetachOnDrop {
    fn drop(&mut self) {
        if let Some(host) = Host::upgrade(&self.host) {
            host.detach_client(self.client_id);
        }
    }
}

/// A `_zed` request's params.
fn parse<T: serde::de::DeserializeOwned>(request: &UntypedMessage) -> Result<T, Error> {
    serde_json::from_value(request.params().clone())
        .map_err(|error| Error::invalid_params().data(error.to_string()))
}

/// Answers a request whose asker may have gone away meanwhile, which only
/// Detaches it.
fn respond(responder: Responder, result: Result<Value, Error>) {
    if let Err(error) = responder.respond_with_result(result) {
        log::debug!("couldn't answer a request: {error}");
    }
}
