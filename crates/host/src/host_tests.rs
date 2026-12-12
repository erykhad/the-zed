use super::*;
use agent_client_protocol::{
    Agent, Channel, Client, Dispatch, Error, Handled, UntypedMessage,
    schema::ProtocolVersion,
    v1,
    v2::{self, InitializeOutcome, Responder, schema as acp},
};
use futures::{channel::oneshot, future::BoxFuture};
use parking_lot::Mutex;
use scheduler::{BackgroundExecutor, Task, TestScheduler};
use serde_json::{Value, json};
use std::{collections::VecDeque, path::PathBuf, sync::Arc};

const AGENT_ID: &str = "claude-acp";

#[test]
fn prompt_turn_relays_updates_in_order() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;

        let prompt = client.request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "Hello"}]}),
        );
        let (request, responder) = agent.next_request().await;
        assert_eq!(request.method(), "session/prompt");
        assert_eq!(
            request.params()["prompt"],
            json!([{"type": "text", "text": "Hello"}])
        );
        responder
            .respond(json!({"messageId": "message-1"}))
            .expect("prompt receipt");
        agent.send_update(&session_id, running());
        agent.send_update(&session_id, agent_text("Hi"));
        agent.send_update(&session_id, agent_text(" there"));
        agent.send_update(&session_id, idle(acp::StopReason::EndTurn));

        assert_eq!(
            prompt.await.expect("prompt response"),
            json!({"messageId": "message-1"})
        );
        let updates = client.next_updates(4).await;
        assert_eq!(
            updates,
            vec![
                update_json(&session_id, running()),
                update_json(&session_id, agent_text("Hi")),
                update_json(&session_id, agent_text(" there")),
                update_json(&session_id, idle(acp::StopReason::EndTurn)),
            ]
        );
    });
}

#[test]
fn agent_starts_from_the_resolved_launch_and_sessions_get_its_mcp_servers() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");

        let new_session = client.request(
            "session/new",
            json!({
                "cwd": "/project",
                "mcpServers": [{"type": "http", "name": "from-client", "url": "http://client", "headers": []}],
            }),
        );
        let (request, responder) = agent.next_request().await;
        assert_eq!(request.method(), "session/new");
        assert_eq!(request.params()["cwd"], json!("/project"));
        assert_eq!(
            request.params()["mcpServers"],
            serde_json::to_value(&test_launch().mcp_servers).expect("serialize MCP servers")
        );
        responder
            .respond(json!({"sessionId": "session-1"}))
            .expect("new session response");
        new_session.await.expect("new session");

        assert_eq!(
            launcher.resolved.lock().clone(),
            vec![AgentId::from(AGENT_ID)]
        );
        assert_eq!(launcher.started.lock().clone(), vec![test_launch()]);
    });
}

#[test]
fn cancel_from_the_client_reaches_the_agent_and_ends_the_turn() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        let prompt = client.request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "Work"}]}),
        );
        let (_, responder) = agent.next_request().await;
        responder
            .respond(json!({"messageId": "message-1"}))
            .expect("prompt receipt");
        agent.send_update(&session_id, running());
        prompt.await.expect("prompt response");
        client.next_updates(1).await;

        client.notify("session/cancel", json!({"sessionId": session_id}));
        let cancel = agent.next_notification().await;
        assert_eq!(cancel.method(), "session/cancel");
        assert_eq!(cancel.params(), &json!({"sessionId": session_id}));
        agent.send_update(&session_id, idle(acp::StopReason::Cancelled));

        assert_eq!(
            client.next_updates(1).await,
            vec![update_json(&session_id, idle(acp::StopReason::Cancelled))]
        );
    });
}

#[test]
fn permission_request_round_trips_through_the_host() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;

        let request = acp::RequestPermissionRequest::new(
            session_id.clone(),
            "Run `rm -rf build`?",
            vec![
                acp::PermissionOption::new("allow", "Allow", acp::PermissionOptionKind::AllowOnce),
                acp::PermissionOption::new("deny", "Deny", acp::PermissionOptionKind::RejectOnce),
            ],
        );
        let answer = executor.spawn(agent.connection.send_request(request.clone()).block_task());

        let (relayed, responder) = client.next_request().await;
        assert_eq!(relayed.method(), "session/request_permission");
        assert_eq!(
            relayed.params(),
            &serde_json::to_value(&request).expect("serialize permission request")
        );
        responder
            .respond(
                serde_json::to_value(acp::RequestPermissionResponse::new(
                    acp::RequestPermissionOutcome::Selected(acp::SelectedPermissionOutcome::new(
                        "allow",
                    )),
                ))
                .expect("serialize permission answer"),
            )
            .expect("answer permission");

        assert_eq!(
            answer.await.expect("permission answer").outcome,
            acp::RequestPermissionOutcome::Selected(acp::SelectedPermissionOutcome::new("allow"))
        );
    });
}

#[test]
fn elicitations_reach_the_client_that_can_answer_them() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");

        // A sign-in prompt is scoped to the client's own request, so the
        // client must see its own request id, not the Host's.
        let new_session = client.connection.send_request(
            UntypedMessage::new("session/new", json!({"cwd": "/project", "mcpServers": []}))
                .expect("message"),
        );
        let client_request_id = new_session.id().clone();
        let new_session = executor.spawn(new_session.block_task());
        let (_, new_session_responder) = agent.next_request().await;
        let sign_in = executor.spawn(
            agent
                .connection
                .send_request(acp::CreateElicitationRequest::new(
                    acp::ElicitationFormMode::new(
                        acp::ElicitationRequestScope::new(new_session_responder.id().clone()),
                        acp::ElicitationSchema::new(),
                    ),
                    "Sign in to continue",
                ))
                .block_task(),
        );
        let (relayed, responder) = client.next_request().await;
        assert_eq!(relayed.method(), "elicitation/create");
        assert_eq!(
            relayed.params()["requestId"],
            serde_json::to_value(&client_request_id).expect("serialize request id")
        );
        responder
            .respond(json!({"action": "decline"}))
            .expect("answer sign-in");
        assert_eq!(
            sign_in.await.expect("sign-in answer").action,
            acp::ElicitationAction::Decline
        );
        new_session_responder
            .respond(json!({"sessionId": "session-1"}))
            .expect("new session response");
        new_session.await.expect("new session");

        let question = executor.spawn(
            agent
                .connection
                .send_request(acp::CreateElicitationRequest::new(
                    acp::ElicitationFormMode::new(
                        acp::ElicitationSessionScope::new("session-1"),
                        acp::ElicitationSchema::new(),
                    ),
                    "Which branch?",
                ))
                .block_task(),
        );
        let (relayed, responder) = client.next_request().await;
        assert_eq!(relayed.method(), "elicitation/create");
        assert_eq!(relayed.params()["sessionId"], json!("session-1"));
        responder
            .respond(json!({"action": "cancel"}))
            .expect("answer question");
        assert_eq!(
            question.await.expect("question answer").action,
            acp::ElicitationAction::Cancel
        );
    });
}

#[test]
fn unknown_zed_extensions_and_fields_are_ignored() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;

        client.notify("_zed/from_the_future", json!({"sessionId": session_id}));
        let error = client
            .request("_zed/ask_the_future", json!({"sessionId": session_id}))
            .await
            .expect_err("unknown _zed request");
        assert_eq!(
            error.code,
            agent_client_protocol::ErrorCode::METHOD_NOT_FOUND
        );

        let prompt_params = json!({
            "sessionId": session_id,
            "prompt": [{"type": "text", "text": "Hello", "futureField": 1}],
            "futureField": {"nested": true},
            "_meta": {"zed": {"futureKey": "value"}},
        });
        let prompt = client.request("session/prompt", prompt_params.clone());
        let (request, responder) = agent.next_request().await;
        assert_eq!(request.method(), "session/prompt");
        assert_eq!(request.params(), &prompt_params);
        assert!(
            agent.notifications.is_empty(),
            "the agent must not see the Host's own extensions"
        );
        responder
            .respond(json!({"messageId": "message-1", "futureField": true}))
            .expect("prompt receipt");
        assert_eq!(
            prompt.await.expect("prompt response"),
            json!({"messageId": "message-1", "futureField": true})
        );

        let update = json!({
            "sessionId": session_id,
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "messageId": "reply-1",
                "content": {"type": "text", "text": "Hi"},
                "futureField": [1, 2],
                "_meta": {"_claude/rateLimit": {"status": "allowed"}},
            },
            "futureField": "kept",
            "_meta": {"zed": {"futureKey": 1}},
        });
        agent.notify("session/update", update.clone());
        agent.notify(
            "_zed/agent_from_the_future",
            json!({"sessionId": session_id, "value": 1}),
        );
        assert_eq!(
            client.next_notification().await,
            ("session/update".into(), update)
        );
        assert_eq!(
            client.next_notification().await,
            (
                "_zed/agent_from_the_future".into(),
                json!({"sessionId": session_id, "value": 1})
            )
        );
    });
}

#[test]
fn v1_only_agent_is_refused_with_a_clear_error() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        launcher.agents.lock().push_back(AgentProcess::new(
            Agent.v1().on_receive_request(
                async |request: v1::schema::InitializeRequest, responder, _| {
                    responder.respond(v1::schema::InitializeResponse::new(
                        request.protocol_version,
                    ))
                },
                agent_client_protocol::on_receive_request!(),
            ),
            (),
        ));
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;

        let error = client
            .initialize(AGENT_ID)
            .await
            .expect_err("a v1-only agent must be refused");

        assert_eq!(error.code, agent_client_protocol::ErrorCode::from(-32022));
        assert!(
            error.message.contains("ACP v1"),
            "unclear message: {}",
            error.message
        );
        // The data Zed reads to fall back to launching the agent itself.
        assert_eq!(error.data, Some(json!({"requested": 2, "supported": [1]})));
    });
}

fn test_launch() -> LaunchDescription {
    LaunchDescription {
        command: PathBuf::from("/opt/agents/claude-agent-acp"),
        args: vec!["--stdio".into()],
        env: [(
            "CLAUDE_CONFIG_DIR".to_string(),
            "/home/me/.claude".to_string(),
        )]
        .into_iter()
        .collect(),
        mcp_servers: vec![acp::McpServer::Http(acp::McpServerHttp::new(
            "from-host-settings",
            "http://localhost:9000",
        ))],
    }
}

fn running() -> acp::SessionUpdate {
    acp::SessionUpdate::StateUpdate(acp::StateUpdate::Running(acp::RunningStateUpdate::new()))
}

fn idle(stop_reason: acp::StopReason) -> acp::SessionUpdate {
    acp::SessionUpdate::StateUpdate(acp::StateUpdate::Idle(
        acp::IdleStateUpdate::new().stop_reason(stop_reason),
    ))
}

fn agent_text(text: &str) -> acp::SessionUpdate {
    acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(text.into(), "reply-1"))
}

fn update_json(session_id: &str, update: acp::SessionUpdate) -> Value {
    serde_json::to_value(acp::UpdateSessionNotification::new(
        session_id.to_string(),
        update,
    ))
    .expect("serialize update")
}

struct TestLauncher {
    agents: Mutex<VecDeque<AgentProcess>>,
    resolved: Mutex<Vec<AgentId>>,
    started: Mutex<Vec<LaunchDescription>>,
}

impl TestLauncher {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            agents: Mutex::default(),
            resolved: Mutex::default(),
            started: Mutex::default(),
        })
    }
}

impl AgentLauncher for TestLauncher {
    fn resolve(&self, agent_id: &AgentId) -> BoxFuture<'static, anyhow::Result<LaunchDescription>> {
        self.resolved.lock().push(agent_id.clone());
        Box::pin(async { Ok(test_launch()) })
    }

    fn start(&self, launch: &LaunchDescription) -> anyhow::Result<AgentProcess> {
        self.started.lock().push(launch.clone());
        self.agents
            .lock()
            .pop_front()
            .ok_or_else(|| anyhow::anyhow!("no fake agent left to start"))
    }
}

/// A scripted ACP v2 agent. The test answers every request it receives.
struct FakeAgent {
    connection: v2::ConnectionTo<Client>,
    requests: async_channel::Receiver<(UntypedMessage, Responder)>,
    notifications: async_channel::Receiver<UntypedMessage>,
    _task: Task<()>,
}

impl FakeAgent {
    /// Creates the agent and queues it as the next process `launcher` starts.
    async fn launch(launcher: &TestLauncher, executor: &BackgroundExecutor) -> Self {
        let (host_end, agent_end) = Channel::duplex();
        let (request_sender, requests) = async_channel::unbounded();
        let (notification_sender, notifications) = async_channel::unbounded();
        let (connection_sender, connection) = oneshot::channel();
        let task = executor.spawn(async move {
            let result = Agent
                .v2()
                .on_receive_request(
                    async |_: acp::InitializeRequest,
                           responder: Responder<acp::InitializeResponse>,
                           _| {
                        responder.respond(acp::InitializeResponse::new(
                            ProtocolVersion::V2,
                            acp::Implementation::new("fake-agent", "1"),
                        ))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_dispatch(
                    async move |dispatch: v2::Dispatch, _: v2::ConnectionTo<Client>| {
                        match dispatch {
                            Dispatch::Request(request, responder) => {
                                request_sender
                                    .try_send((request, responder))
                                    .expect("request receiver");
                            }
                            Dispatch::Notification(notification) => {
                                notification_sender
                                    .try_send(notification)
                                    .expect("notification receiver");
                            }
                            response @ Dispatch::Response(..) => {
                                return Ok(Handled::No {
                                    message: response,
                                    retry: false,
                                });
                            }
                        }
                        Ok(Handled::Yes)
                    },
                    agent_client_protocol::on_receive_dispatch!(),
                )
                .connect_with(agent_end, async move |connection| {
                    connection_sender
                        .send(connection.clone())
                        .map_err(|_| Error::internal_error())?;
                    connection.incoming_closed().await;
                    Ok(())
                })
                .await;
            if let Err(error) = result {
                log::info!("fake agent stopped: {error}");
            }
        });
        launcher
            .agents
            .lock()
            .push_back(AgentProcess::new(host_end, ()));
        Self {
            connection: connection.await.expect("fake agent connection"),
            requests,
            notifications,
            _task: task,
        }
    }

    async fn next_request(&self) -> (UntypedMessage, Responder) {
        self.requests.recv().await.expect("agent request")
    }

    async fn next_notification(&self) -> UntypedMessage {
        self.notifications.recv().await.expect("agent notification")
    }

    fn send_update(&self, session_id: &str, update: acp::SessionUpdate) {
        self.connection
            .send_notification(acp::UpdateSessionNotification::new(
                session_id.to_string(),
                update,
            ))
            .expect("send update");
    }

    fn notify(&self, method: &str, params: Value) {
        self.connection
            .send_notification(UntypedMessage::new(method, params).expect("message"))
            .expect("send notification");
    }
}

/// A client Attached to the Host, playing Zed.
struct FakeClient {
    connection: v2::ConnectionTo<Agent>,
    executor: BackgroundExecutor,
    requests: async_channel::Receiver<(UntypedMessage, Responder)>,
    notifications: async_channel::Receiver<UntypedMessage>,
    _task: Task<()>,
    _host_task: Task<()>,
}

impl FakeClient {
    async fn attach(host: &Host, executor: &BackgroundExecutor) -> Self {
        let (host_end, client_end) = Channel::duplex();
        let host_task = host.serve_client(host_end);
        let (request_sender, requests) = async_channel::unbounded();
        let (notification_sender, notifications) = async_channel::unbounded();
        let (connection_sender, connection) = oneshot::channel();
        let task = executor.spawn(async move {
            let result = Client
                .v2()
                .on_receive_dispatch(
                    async move |dispatch: v2::Dispatch, _: v2::ConnectionTo<Agent>| {
                        match dispatch {
                            Dispatch::Request(request, responder) => {
                                request_sender
                                    .try_send((request, responder))
                                    .expect("request receiver");
                            }
                            Dispatch::Notification(notification) => {
                                notification_sender
                                    .try_send(notification)
                                    .expect("notification receiver");
                            }
                            response @ Dispatch::Response(..) => {
                                return Ok(Handled::No {
                                    message: response,
                                    retry: false,
                                });
                            }
                        }
                        Ok(Handled::Yes)
                    },
                    agent_client_protocol::on_receive_dispatch!(),
                )
                .connect_with(client_end, async move |connection| {
                    connection_sender
                        .send(connection.clone())
                        .map_err(|_| Error::internal_error())?;
                    connection.incoming_closed().await;
                    Ok(())
                })
                .await;
            if let Err(error) = result {
                log::info!("fake client stopped: {error}");
            }
        });
        Self {
            connection: connection.await.expect("fake client connection"),
            executor: executor.clone(),
            requests,
            notifications,
            _task: task,
            _host_task: host_task,
        }
    }

    async fn initialize(&self, agent_id: &str) -> Result<acp::InitializeResponse, Error> {
        let mut meta = acp::Meta::new();
        meta.insert("zed".into(), json!({"agent": agent_id}));
        let request = acp::InitializeRequest::new(
            ProtocolVersion::V2,
            acp::Implementation::new("fake-zed", "1"),
        )
        .meta(meta);
        match self
            .connection
            .send_initialize(request)
            .block_task()
            .await?
        {
            InitializeOutcome::Initialized(response) => Ok(*response),
            outcome => panic!("unexpected initialize outcome: {outcome:?}"),
        }
    }

    async fn new_session(&self, agent: &FakeAgent) -> String {
        let response = self.request("session/new", json!({"cwd": "/project", "mcpServers": []}));
        let (request, responder) = agent.next_request().await;
        assert_eq!(request.method(), "session/new");
        responder
            .respond(json!({"sessionId": "session-1"}))
            .expect("new session response");
        let response = response.await.expect("new session");
        response["sessionId"]
            .as_str()
            .expect("session id")
            .to_string()
    }

    fn request(&self, method: &str, params: Value) -> Task<Result<Value, Error>> {
        let request = self
            .connection
            .send_request(UntypedMessage::new(method, params).expect("message"));
        self.executor.spawn(request.block_task())
    }

    fn notify(&self, method: &str, params: Value) {
        self.connection
            .send_notification(UntypedMessage::new(method, params).expect("message"))
            .expect("send notification");
    }

    async fn next_request(&self) -> (UntypedMessage, Responder) {
        self.requests.recv().await.expect("client request")
    }

    async fn next_notification(&self) -> (String, Value) {
        let notification = self
            .notifications
            .recv()
            .await
            .expect("client notification");
        notification.into_parts()
    }

    async fn next_updates(&self, count: usize) -> Vec<Value> {
        let mut updates = Vec::new();
        while updates.len() < count {
            let (method, params) = self.next_notification().await;
            assert_eq!(method, "session/update");
            updates.push(params);
        }
        updates
    }
}
