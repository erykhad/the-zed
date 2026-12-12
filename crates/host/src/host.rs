//! The Host: a headless relay that runs agents and keeps their Threads going
//! while clients Attach and Detach (ADR 0012).
//!
//! Toward each agent the Host is an ACP v2 client, and toward each Attached
//! client it acts as that agent. It relays traffic verbatim, so fields and
//! `_meta` it doesn't know survive in both directions. `_zed/` methods are
//! the Host's own; it never passes them to an agent.

mod agent_process;
#[cfg(test)]
mod host_tests;

pub use agent_process::{AgentId, AgentLauncher, AgentProcess, LaunchDescription};

use agent_client_protocol::{
    Agent, Client, ConnectTo, Dispatch, Error, ErrorCode, Handled, UntypedMessage,
    schema::ProtocolVersion,
    v2::{self, InitializeOutcome, Responder, schema as acp},
};
use collections::HashMap;
use futures::{
    FutureExt as _,
    channel::oneshot,
    future::{Either, Shared},
};
use parking_lot::{Mutex, MutexGuard};
use scheduler::{BackgroundExecutor, Task};
use serde_json::Value;
use std::sync::{Arc, Weak};

const ZED_EXTENSION_PREFIX: &str = "_zed/";
const CANCEL_REQUEST_METHOD: &str = "$/cancel_request";

#[derive(Clone)]
pub struct Host(Arc<HostInner>);

struct HostInner {
    executor: BackgroundExecutor,
    launcher: Arc<dyn AgentLauncher>,
    state: Mutex<HostState>,
}

#[derive(Default)]
struct HostState {
    next_client_id: u64,
    next_agent_generation: u64,
    clients: HashMap<ClientId, AttachedClient>,
    agents: HashMap<AgentId, AgentSlot>,
    threads: HashMap<ThreadKey, Thread>,
    /// Client requests waiting for an agent's answer, by the id the Host
    /// gave them toward the agent, with the client and the client's own id.
    /// An elicitation scoped to one of them goes to that client, under the
    /// client's id.
    forwarded_requests: HashMap<(AgentId, acp::RequestId), (ClientId, acp::RequestId)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ClientId(u64);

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
    attached: Vec<ClientId>,
}

type AgentStartup = Shared<Task<Result<Arc<RunningAgent>, Error>>>;

struct AgentSlot {
    generation: u64,
    startup: AgentStartup,
}

struct RunningAgent {
    connection: v2::ConnectionTo<Agent>,
    initialize_response: Value,
    launch: LaunchDescription,
    /// Dropping this stops the agent's connection and process.
    _stop: oneshot::Sender<()>,
}

impl Host {
    /// `executor` comes from the caller, so that tests can run the Host on a
    /// test scheduler and `remote_server` on its own executor.
    pub fn new(executor: BackgroundExecutor, launcher: Arc<dyn AgentLauncher>) -> Self {
        Self(Arc::new(HostInner {
            executor,
            launcher,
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
        let host = self.clone();
        self.0.executor.spawn(async move {
            if let Err(error) = connection.await {
                log::info!("client connection ended: {error}");
            }
            host.detach_client(client_id);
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
        match dispatch {
            Dispatch::Request(request, responder) => {
                if request.method() == "initialize" {
                    self.initialize_client(client_id, request, responder, connection);
                } else {
                    self.forward_client_request(client_id, request, responder);
                }
                Handled::Yes
            }
            Dispatch::Notification(notification) => {
                self.forward_client_notification(client_id, notification);
                Handled::Yes
            }
            response @ Dispatch::Response(..) => Handled::No {
                message: response,
                retry: false,
            },
        }
    }

    fn initialize_client(
        &self,
        client_id: ClientId,
        request: UntypedMessage,
        responder: Responder,
        connection: v2::ConnectionTo<Client>,
    ) {
        let Some(agent_id) = request
            .params()
            .pointer("/_meta/zed/agent")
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
        self.state().clients.insert(
            client_id,
            AttachedClient {
                connection: connection.clone(),
                agent_id: agent_id.clone(),
            },
        );
        let startup = self.agent(agent_id, initialize);
        let spawned = connection.spawn(async move {
            let response = startup.await.map(|agent| agent.initialize_response.clone());
            respond(responder, response);
            Ok(())
        });
        if let Err(error) = spawned {
            log::warn!("couldn't answer a client's initialize: {error}");
        }
    }

    /// Returns the agent's running connection, starting the agent if it
    /// isn't running. The first client to need an agent initializes it with
    /// its own `initialize` request; later clients share it.
    fn agent(&self, agent_id: AgentId, initialize: acp::InitializeRequest) -> AgentStartup {
        let mut state = self.state();
        if let Some(slot) = state.agents.get(&agent_id) {
            return slot.startup.clone();
        }
        let generation = state.next_agent_generation;
        state.next_agent_generation += 1;
        let startup = self
            .0
            .executor
            .spawn(start_agent(
                Arc::downgrade(&self.0),
                self.0.launcher.clone(),
                self.0.executor.clone(),
                agent_id.clone(),
                generation,
                initialize,
            ))
            .shared();
        state.agents.insert(
            agent_id,
            AgentSlot {
                generation,
                startup: startup.clone(),
            },
        );
        startup
    }

    fn forget_agent(&self, agent_id: &AgentId, generation: u64) {
        let mut state = self.state();
        if state
            .agents
            .get(agent_id)
            .is_some_and(|slot| slot.generation == generation)
        {
            state.agents.remove(agent_id);
        }
    }

    fn client_agent(&self, client_id: ClientId) -> Option<(AgentId, Arc<RunningAgent>)> {
        let state = self.state();
        let agent_id = &state.clients.get(&client_id)?.agent_id;
        let agent = state.agents.get(agent_id)?.startup.peek()?.as_ref().ok()?;
        Some((agent_id.clone(), agent.clone()))
    }

    fn forward_client_request(
        &self,
        client_id: ClientId,
        mut request: UntypedMessage,
        responder: Responder,
    ) {
        if request.method().starts_with(ZED_EXTENSION_PREFIX) {
            respond(responder, Err(Error::method_not_found()));
            return;
        }
        let Some((agent_id, agent)) = self.client_agent(client_id) else {
            respond(
                responder,
                Err(Error::internal_error().data("The agent isn't running")),
            );
            return;
        };
        let method = request.method().to_string();
        match method.as_str() {
            "session/new" => match serde_json::to_value(&agent.launch.mcp_servers) {
                Ok(mcp_servers) => {
                    if let Some(params) = request.params.as_object_mut() {
                        params.insert("mcpServers".into(), mcp_servers);
                    }
                }
                Err(error) => {
                    respond(responder, Err(error.into()));
                    return;
                }
            },
            // The agent replays a resumed session before it answers, so the
            // client must be Attached first.
            "session/resume" => {
                if let Some(session_id) = session_id(request.params()) {
                    self.attach(client_id, &agent_id, session_id);
                }
            }
            _ => {}
        }

        let prepared = agent
            .connection
            .prepare_request(request)
            .forward_cancellation_from(responder.cancellation());
        let forwarded = (agent_id.clone(), prepared.id().clone());
        self.state()
            .forwarded_requests
            .insert(forwarded.clone(), (client_id, responder.id().clone()));
        let weak_host = Arc::downgrade(&self.0);
        let registered = prepared.on_receiving_result({
            let forwarded = forwarded.clone();
            async move |result| {
                if let Some(host) = Host::upgrade(&weak_host) {
                    host.state().forwarded_requests.remove(&forwarded);
                    if method == "session/new"
                        && let Ok(response) = &result
                        && let Some(session_id) = session_id(response)
                    {
                        host.attach(client_id, &agent_id, session_id);
                    }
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
        let Some((agent_id, agent)) = self.client_agent(client_id) else {
            log::debug!(
                "dropped a {} notification: the client's agent isn't running",
                notification.method()
            );
            return;
        };
        if let Err(error) = agent.connection.send_notification(notification) {
            log::warn!("couldn't forward a notification to {agent_id}: {error}");
        }
    }

    fn attach(&self, client_id: ClientId, agent_id: &AgentId, session_id: acp::SessionId) {
        let mut state = self.state();
        if !state.clients.contains_key(&client_id) {
            return;
        }
        let thread = state
            .threads
            .entry(ThreadKey {
                agent_id: agent_id.clone(),
                session_id,
            })
            .or_default();
        if !thread.attached.contains(&client_id) {
            thread.attached.push(client_id);
        }
    }

    fn detach_client(&self, client_id: ClientId) {
        let mut state = self.state();
        state.clients.remove(&client_id);
        for thread in state.threads.values_mut() {
            thread.attached.retain(|attached| *attached != client_id);
        }
    }

    fn handle_agent_dispatch(
        &self,
        agent_id: &AgentId,
        dispatch: v2::Dispatch,
    ) -> Handled<v2::Dispatch> {
        match dispatch {
            Dispatch::Request(request, responder) => {
                self.relay_agent_request(agent_id, request, responder);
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
        }
    }

    fn relay_agent_notification(&self, agent_id: &AgentId, notification: UntypedMessage) {
        let recipients = {
            let state = self.state();
            match session_id(notification.params()) {
                Some(session_id) => state.attached_clients(agent_id, session_id),
                None => state.clients_of(agent_id),
            }
        };
        for connection in recipients {
            if let Err(error) = connection.send_notification(notification.clone()) {
                log::debug!(
                    "couldn't relay {} to a client: {error}",
                    notification.method()
                );
            }
        }
    }

    fn relay_agent_request(
        &self,
        agent_id: &AgentId,
        mut request: UntypedMessage,
        responder: Responder,
    ) {
        let recipient = {
            let state = self.state();
            if let Some(session_id) = session_id(request.params()) {
                state
                    .attached_clients(agent_id, session_id)
                    .into_iter()
                    .next()
            } else if let Some(request_id) = request
                .params()
                .get("requestId")
                .and_then(|id| serde_json::from_value::<acp::RequestId>(id.clone()).ok())
            {
                // Scoped to a client's request: it goes to that client, which
                // knows the request by its own id.
                state
                    .forwarded_requests
                    .get(&(agent_id.clone(), request_id))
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
    fn attached_clients(
        &self,
        agent_id: &AgentId,
        session_id: acp::SessionId,
    ) -> Vec<v2::ConnectionTo<Client>> {
        let key = ThreadKey {
            agent_id: agent_id.clone(),
            session_id,
        };
        self.threads
            .get(&key)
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

async fn start_agent(
    weak_host: Weak<HostInner>,
    launcher: Arc<dyn AgentLauncher>,
    executor: BackgroundExecutor,
    agent_id: AgentId,
    generation: u64,
    initialize: acp::InitializeRequest,
) -> Result<Arc<RunningAgent>, Error> {
    let result = async {
        let launch = launcher.resolve(&agent_id).await.map_err(|error| {
            Error::internal_error().data(format!(
                "Couldn't resolve how to start {agent_id}: {error:#}"
            ))
        })?;
        let AgentProcess {
            transport,
            keep_alive,
        } = launcher.start(&launch).map_err(|error| {
            Error::internal_error().data(format!("Couldn't start {agent_id}: {error:#}"))
        })?;

        let (connection_sender, connection) = oneshot::channel();
        let (stop, stopped) = oneshot::channel::<()>();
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
                                    Ok(host.handle_agent_dispatch(&agent_id, dispatch))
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
                        host.forget_agent(&agent_id, generation);
                    }
                }
            })
            .detach();

        let connection = connection.await.map_err(|_| {
            Error::internal_error().data(format!("{agent_id} closed its connection while starting"))
        })?;
        let response = match connection.send_initialize(initialize).block_task().await {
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
        Ok(Arc::new(RunningAgent {
            connection,
            initialize_response: serde_json::to_value(response)?,
            launch,
            _stop: stop,
        }))
    }
    .await;
    if let Err(error) = &result {
        log::warn!("couldn't start {agent_id}: {error}");
        if let Some(host) = Host::upgrade(&weak_host) {
            host.forget_agent(&agent_id, generation);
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

fn session_id(params: &Value) -> Option<acp::SessionId> {
    params
        .get("sessionId")
        .and_then(Value::as_str)
        .map(|session_id| acp::SessionId::new(session_id))
}

/// Answers a request whose asker may have gone away meanwhile, which only
/// Detaches it.
fn respond(responder: Responder, result: Result<Value, Error>) {
    if let Err(error) = responder.respond_with_result(result) {
        log::debug!("couldn't answer a request: {error}");
    }
}
