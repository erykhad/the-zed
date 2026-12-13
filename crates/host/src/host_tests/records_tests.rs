use super::*;
use crate::records::Records;
use std::{path::Path, time::Duration};

#[test]
fn a_fresh_host_lists_no_threads_and_resuming_an_agent_session_creates_a_record() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        assert_eq!(
            client
                .request("session/list", json!({}))
                .await
                .expect("session list"),
            json!({"sessions": []})
        );

        let resume = client.request(
            "session/resume",
            json!({
                "sessionId": "from-before",
                "cwd": "/project",
                "mcpServers": [{"type": "http", "name": "from-client", "url": "http://client", "headers": []}],
                "replayFrom": {"type": LAST_TURNS_REPLAY_CURSOR, "count": 1},
            }),
        );
        let (request, responder) = agent.next_request().await;
        assert_eq!(request.method(), "session/resume");
        assert_eq!(
            request.params(),
            &json!({
                "sessionId": "from-before",
                "cwd": "/project",
                "mcpServers": serde_json::to_value(&test_launch().mcp_servers).expect("serialize"),
                "replayFrom": {"type": "start"},
            }),
            "the agent replays the whole session once, with the launch's MCP servers"
        );
        agent.play_turn("from-before", 0);
        agent.play_turn("from-before", 1);
        responder.respond(json!({})).expect("resume response");

        let response = resume.await.expect("resume");
        assert_eq!(
            response["_meta"]["zed"]["replay"],
            json!({"fromTurn": 1, "turnCount": 2})
        );
        let mut expected = turn_updates("from-before", 1);
        expected.extend([
            update("from-before", replay_complete()),
            update("from-before", idle(acp::StopReason::EndTurn)),
            thread_status("from-before", "stopped"),
            empty_message_queue("from-before"),
        ]);
        assert_eq!(client.take_notifications(), expected);

        let sessions = client
            .request("session/list", json!({}))
            .await
            .expect("session list");
        assert_eq!(sessions["sessions"][0]["sessionId"], json!("from-before"));
        assert_eq!(sessions["sessions"].as_array().map(Vec::len), Some(1));
    });
}

#[test]
fn a_session_from_before_the_host_is_replayed_by_its_agent_once() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let first = FakeClient::attach(&host, &executor).await;
        first.initialize(AGENT_ID).await.expect("initialize");
        let second = FakeClient::attach(&host, &executor).await;
        second.initialize(AGENT_ID).await.expect("initialize");
        let resume_params = json!({
            "sessionId": "from-before",
            "cwd": "/project",
            "mcpServers": [],
            "replayFrom": {"type": LAST_TURNS_REPLAY_CURSOR, "count": 1},
        });

        let failed = first.request("session/resume", resume_params.clone());
        let (request, responder) = agent.next_request().await;
        assert_eq!(request.method(), "session/resume");
        agent.play_turn("from-before", 0);
        scheduler.run();
        responder
            .respond_with_error(Error::internal_error())
            .expect("fail the resume");
        failed.await.expect_err("the replay failed partway");

        let first_resume = first.request("session/resume", resume_params.clone());
        let (request, responder) = agent.next_request().await;
        assert_eq!(request.method(), "session/resume");
        let second_resume = second.request("session/resume", resume_params);
        scheduler.run();
        assert!(
            agent.requests.is_empty(),
            "a resume during the replay waits for it"
        );
        agent.play_turn("from-before", 0);
        agent.play_turn("from-before", 1);
        responder.respond(json!({})).expect("resume response");

        for resume in [first_resume, second_resume] {
            let response = resume.await.expect("resume");
            assert_eq!(
                response["_meta"]["zed"]["replay"],
                json!({"fromTurn": 1, "turnCount": 2}),
                "the failed replay's turn isn't recorded twice"
            );
        }
    });
}

#[test]
fn records_survive_a_host_restart_and_their_threads_list_as_stopped() {
    let database = tempfile::tempdir().expect("temporary folder");
    let database = database.path().join("host.db");
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = open_host(&database, &executor, launcher.clone()).await;
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        agent.play_turn(&session_id, 0);
        agent.send_update(&session_id, user_message("user-1", "Keep going"));
        agent.send_update(&session_id, running());
        agent.send_update(&session_id, agent_text("Halfway"));
        client
            .request(
                RENAME_THREAD_METHOD,
                json!({"sessionId": session_id, "title": "Parser work"}),
            )
            .await
            .expect("rename");

        // The Host goes away mid-turn, as in a crash.
        drop(client);
        drop(agent);
        drop(host);
        scheduler.run();

        let launcher = ResolvingLauncher::new(other_launch());
        let host = open_host(&database, &executor, launcher.clone()).await;
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        assert_eq!(
            client
                .request("session/list", json!({}))
                .await
                .expect("session list"),
            json!({"sessions": [{
                "sessionId": session_id,
                "cwd": "/project",
                "title": "Parser work",
                "updatedAt": TEST_START_TIME,
                "archived": false,
                "_meta": {"zed": {"status": "stopped", "createdAt": TEST_START_TIME}},
            }]})
        );

        client
            .resume(&session_id, json!({"type": "start"}))
            .await
            .expect("resume");
        let mut expected = turn_updates(&session_id, 0);
        expected.extend([
            update(&session_id, user_message("user-1", "Keep going")),
            update(&session_id, agent_text("Halfway")),
            update(&session_id, replay_complete()),
            update_raw(
                &session_id,
                json!({"sessionUpdate": "state_update", "state": "idle"}),
            ),
            thread_status(&session_id, "stopped"),
            (
                "_zed/message_queue".into(),
                json!({"sessionId": session_id, "messages": [], "paused": true}),
            ),
        ]);
        assert_eq!(client.take_notifications(), expected);
        assert!(
            launcher.agents.started.lock().is_empty() && launcher.agents.resolved.lock().is_empty(),
            "Attaching after a restart never starts the agent"
        );
    });
}

#[test]
fn resuming_a_stopped_thread_relaunches_the_agent_with_its_saved_launch() {
    let database = tempfile::tempdir().expect("temporary folder");
    let database = database.path().join("host.db");
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = open_host(&database, &executor, launcher.clone()).await;
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        agent.play_turn(&session_id, 0);
        scheduler.run();
        drop(client);
        drop(agent);
        drop(host);
        scheduler.run();

        // The settings changed meanwhile, which applies only to new launches.
        let launcher = ResolvingLauncher::new(other_launch());
        let agent = FakeAgent::launch(&launcher.agents, &executor).await;
        let host = open_host(&database, &executor, launcher.clone()).await;
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");

        let prompt = client.request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "Continue"}]}),
        );
        let (request, responder) = agent.next_request().await;
        assert_eq!(request.method(), "session/resume");
        assert_eq!(
            request.params(),
            &json!({
                "sessionId": session_id,
                "cwd": "/project",
                "mcpServers": serde_json::to_value(&test_launch().mcp_servers).expect("serialize"),
            }),
            "a relaunch resumes the session without replay"
        );
        responder.respond(json!({})).expect("resume response");
        let (request, responder) = agent.next_request().await;
        assert_eq!(request.method(), "session/prompt");
        responder
            .respond(json!({"messageId": "user-1"}))
            .expect("prompt receipt");
        prompt.await.expect("prompt");

        assert_eq!(launcher.agents.started.lock().clone(), vec![test_launch()]);
        assert!(launcher.agents.resolved.lock().is_empty());
    });
}

#[test]
fn a_rename_the_host_cannot_save_fails_and_reaches_no_other_client() {
    let database = tempfile::tempdir().expect("temporary folder");
    let database = database.path().join("host.db");
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = open_host(&database, &executor, launcher.clone()).await;
        let client_a = FakeClient::attach(&host, &executor).await;
        client_a.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client_a.new_session(&agent).await;
        let client_b = FakeClient::attach(&host, &executor).await;
        client_b.initialize(AGENT_ID).await.expect("initialize");
        scheduler.run();
        client_a.take_notifications();
        client_b.take_notifications();
        let listed = client_b
            .request("session/list", json!({}))
            .await
            .expect("session list");

        host.0.records.break_table_for_tests("host_threads").await;
        let error = client_a
            .request(
                RENAME_THREAD_METHOD,
                json!({"sessionId": session_id, "title": "My title"}),
            )
            .await
            .expect_err("the rename isn't saved");
        assert_eq!(error.code, Error::internal_error().code);
        scheduler.run();
        assert_eq!(client_a.take_notifications(), Vec::new());
        assert_eq!(client_b.take_notifications(), Vec::new());
        assert_eq!(
            client_b
                .request("session/list", json!({}))
                .await
                .expect("session list"),
            listed,
            "the rename is undone"
        );
    });
}

#[test]
fn a_rename_or_archive_from_one_client_reaches_another() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client_a = FakeClient::attach(&host, &executor).await;
        client_a.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client_a.new_session(&agent).await;
        agent.send_raw_update(
            &session_id,
            json!({"sessionUpdate": "session_info_update", "title": "Agent's title"}),
        );
        let client_b = FakeClient::attach(&host, &executor).await;
        client_b.initialize(AGENT_ID).await.expect("initialize");
        scheduler.run();
        client_a.take_notifications();

        client_a
            .request(
                RENAME_THREAD_METHOD,
                json!({"sessionId": session_id, "title": "My title"}),
            )
            .await
            .expect("rename");
        scheduler.run();
        let renamed = thread_record(&session_id, Some("My title"), false);
        assert_eq!(client_a.take_notifications(), vec![renamed.clone()]);
        assert_eq!(client_b.take_notifications(), vec![renamed]);

        client_b
            .request(
                ARCHIVE_THREAD_METHOD,
                json!({"sessionId": session_id, "archived": true}),
            )
            .await
            .expect("archive");
        client_b
            .request(
                RENAME_THREAD_METHOD,
                json!({"sessionId": session_id, "title": null}),
            )
            .await
            .expect("drop the rename");
        scheduler.run();
        assert_eq!(
            client_a.take_notifications(),
            vec![
                thread_record(&session_id, Some("My title"), true),
                thread_record(&session_id, Some("Agent's title"), true),
            ]
        );

        let error = client_a
            .request(
                RENAME_THREAD_METHOD,
                json!({"sessionId": "nobody", "title": "Lost"}),
            )
            .await
            .expect_err("an unknown Thread");
        assert_eq!(
            error.code,
            agent_client_protocol::ErrorCode::RESOURCE_NOT_FOUND
        );
        assert!(agent.requests.is_empty(), "records never involve the agent");
    });
}

#[test]
fn the_thread_id_a_client_sends_at_creation_comes_back_to_another_client() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client_a = FakeClient::attach(&host, &executor).await;
        client_a.initialize(AGENT_ID).await.expect("initialize");
        let new_session = client_a.request(
            "session/new",
            json!({"cwd": "/project", "mcpServers": [], "_meta": {"zed": {"threadId": "thread-7"}}}),
        );
        let (_, responder) = agent.next_request().await;
        responder
            .respond(json!({"sessionId": "session-1"}))
            .expect("new session response");
        new_session.await.expect("new session");

        let client_b = FakeClient::attach(&host, &executor).await;
        client_b.initialize(AGENT_ID).await.expect("initialize");
        let sessions = client_b
            .request("session/list", json!({}))
            .await
            .expect("session list");
        assert_eq!(
            sessions["sessions"][0]["_meta"]["zed"]["threadId"],
            json!("thread-7")
        );
    });
}

#[test]
fn an_unused_agent_stops_after_the_idle_timeout_and_the_next_message_resumes_its_session() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        agent.play_turn(&session_id, 0);
        client
            .request("session/close", json!({"sessionId": session_id}))
            .await
            .expect("close");

        scheduler.advance_clock(AGENT_IDLE_TIMEOUT - Duration::from_secs(1));
        assert!(!agent.requests.is_closed(), "stopped too early");
        scheduler.advance_clock(Duration::from_secs(1));
        scheduler.run();
        assert!(agent.requests.is_closed(), "the unused agent keeps running");

        // Attaching replays from the record, without the agent.
        let relaunched = FakeAgent::launch(&launcher, &executor).await;
        client
            .resume(&session_id, json!({"type": "start"}))
            .await
            .expect("resume");
        scheduler.run();
        assert_eq!(launcher.started.lock().len(), 1);
        assert!(relaunched.requests.is_empty());
        client.take_notifications();

        let prompt = client.request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "Question 1"}]}),
        );
        let (request, responder) = relaunched.next_request().await;
        assert_eq!(request.method(), "session/resume");
        assert_eq!(request.params()["sessionId"], json!(session_id));
        assert_eq!(request.params().get("replayFrom"), None);
        responder.respond(json!({})).expect("resume response");
        let (request, responder) = relaunched.next_request().await;
        assert_eq!(request.method(), "session/prompt");
        responder
            .respond(json!({"messageId": "user-1"}))
            .expect("prompt receipt");
        prompt.await.expect("prompt");
        relaunched.play_turn(&session_id, 1);
        scheduler.run();
        assert_eq!(
            launcher.started.lock().clone(),
            vec![test_launch(), test_launch()]
        );

        let other_client = FakeClient::attach(&host, &executor).await;
        other_client.initialize(AGENT_ID).await.expect("initialize");
        other_client
            .resume(&session_id, json!({"type": "start"}))
            .await
            .expect("resume");
        let mut expected = turn_updates(&session_id, 0);
        expected.extend(turn_updates(&session_id, 1));
        expected.extend([
            update(&session_id, replay_complete()),
            update(&session_id, idle(acp::StopReason::EndTurn)),
            thread_status(&session_id, "stopped"),
            empty_message_queue(&session_id),
        ]);
        assert_eq!(
            other_client.take_notifications(),
            expected,
            "the record holds every update exactly once"
        );
    });
}

#[test]
fn an_agent_running_a_turn_is_not_stopped() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        agent.send_update(&session_id, user_message("user-0", "Work all night"));
        agent.send_update(&session_id, running());
        scheduler.run();
        drop(client);

        scheduler.advance_clock(AGENT_IDLE_TIMEOUT * 3);
        scheduler.run();
        assert!(!agent.requests.is_closed());
    });
}

pub(super) async fn open_host(
    database: &Path,
    executor: &BackgroundExecutor,
    launcher: Arc<dyn AgentLauncher>,
) -> Host {
    let records = Records::open_for_tests(database)
        .await
        .expect("open records");
    Host::with_records(executor.clone(), launcher, records).expect("load records")
}

fn other_launch() -> LaunchDescription {
    LaunchDescription {
        command: PathBuf::from("/opt/agents/claude-agent-acp-2"),
        args: Vec::new(),
        env: Default::default(),
        mcp_servers: Vec::new(),
    }
}

fn thread_record(session_id: &str, title: Option<&str>, archived: bool) -> (String, Value) {
    let mut session = json!({
        "sessionId": session_id,
        "cwd": "/project",
        "updatedAt": TEST_START_TIME,
        "archived": archived,
        "_meta": {"zed": {"status": "stopped", "createdAt": TEST_START_TIME}},
    });
    if let Some(title) = title {
        session["title"] = json!(title);
    }
    ("_zed/thread_record".into(), json!({"session": session}))
}

/// Resolves every launch to the one it's given, and starts the fake agents
/// queued on `agents`.
struct ResolvingLauncher {
    agents: Arc<TestLauncher>,
    launch: LaunchDescription,
}

impl ResolvingLauncher {
    fn new(launch: LaunchDescription) -> Arc<Self> {
        Arc::new(Self {
            agents: TestLauncher::new(),
            launch,
        })
    }
}

impl AgentLauncher for ResolvingLauncher {
    fn resolve(&self, agent_id: &AgentId) -> BoxFuture<'static, anyhow::Result<LaunchDescription>> {
        self.agents.resolved.lock().push(agent_id.clone());
        let launch = self.launch.clone();
        Box::pin(async move { Ok(launch) })
    }

    fn start(&self, launch: &LaunchDescription) -> anyhow::Result<AgentProcess> {
        self.agents.start(launch)
    }
}
