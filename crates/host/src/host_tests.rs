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

mod held_prompts_tests;
mod host_id_tests;
mod lifecycle_tests;
mod main_checkouts_tests;
mod message_queue_tests;
mod pull_requests_tests;
mod records_tests;
mod restart_tests;
mod thread_list_tests;
mod usage_limit_tests;
mod watch_wake_ups_tests;

const AGENT_ID: &str = "claude-acp";
/// The test clock's time when a test starts, as records report it.
const TEST_START_TIME: &str = "2025-07-01T23:59:58+00:00";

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
fn sessions_get_only_the_mcp_servers_the_agent_supports() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let stdio_only = acp::SessionCapabilities::new()
            .mcp(acp::McpCapabilities::new().stdio(acp::McpStdioCapabilities::new()));
        let agent = FakeAgent::launch_with_capabilities(
            &launcher,
            &executor,
            acp::AgentCapabilities::new().session(stdio_only),
        )
        .await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");

        let new_session =
            client.request("session/new", json!({"cwd": "/project", "mcpServers": []}));
        let (request, responder) = agent.next_request().await;
        assert_eq!(
            request.params()["mcpServers"],
            json!([]),
            "the launch's HTTP server is left out"
        );
        responder
            .respond(json!({"sessionId": "session-1"}))
            .expect("new session response");
        new_session.await.expect("new session");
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
        let mut expected = serde_json::to_value(&request).expect("serialize permission request");
        expected["_meta"] =
            json!({"zed": {"requestId": relayed.params()["_meta"]["zed"]["requestId"]}});
        assert_eq!(relayed.params(), &expected);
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
            .respond(json!({"action": "decline"}))
            .expect("answer question");
        assert_eq!(
            question.await.expect("question answer").action,
            acp::ElicitationAction::Decline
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

#[test]
fn detached_thread_keeps_running_and_replays_to_the_next_client() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client_a = FakeClient::attach(&host, &executor).await;
        client_a.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client_a.new_session(&agent).await;

        let prompt = client_a.request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "Refactor"}]}),
        );
        let (_, responder) = agent.next_request().await;
        responder
            .respond(json!({"messageId": "user-1"}))
            .expect("prompt receipt");
        agent.send_update(&session_id, user_message("user-1", "Refactor"));
        agent.send_update(&session_id, running());
        agent.send_update(&session_id, agent_text("Working"));
        prompt.await.expect("prompt response");
        client_a.next_updates(3).await;

        drop(client_a);
        agent.send_update(&session_id, agent_text(" still"));
        scheduler.run();
        assert!(
            agent.notifications.is_empty(),
            "Detaching must not cancel the turn"
        );

        let client_b = FakeClient::attach(&host, &executor).await;
        client_b.initialize(AGENT_ID).await.expect("initialize");
        let resume = client_b.resume(&session_id, json!({"type": "start"}));
        scheduler.run();
        assert!(
            agent.requests.is_empty(),
            "the Host replays from its record, without the agent"
        );
        resume.await.expect("resume");
        assert_eq!(
            client_b.take_notifications(),
            vec![
                update(&session_id, user_message("user-1", "Refactor")),
                update(&session_id, agent_text("Working")),
                update(&session_id, agent_text(" still")),
                update(&session_id, replay_complete()),
                update(&session_id, running()),
                thread_status(&session_id, "running"),
                empty_message_queue(&session_id),
            ]
        );

        agent.send_update(&session_id, agent_text(" done"));
        agent.send_update(&session_id, idle(acp::StopReason::EndTurn));
        scheduler.run();
        assert_eq!(
            client_b.take_notifications(),
            vec![
                update(&session_id, agent_text(" done")),
                update(&session_id, idle(acp::StopReason::EndTurn)),
                thread_status(&session_id, "stopped"),
            ]
        );
    });
}

#[test]
fn attached_clients_share_live_updates_and_either_can_prompt() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client_a = FakeClient::attach(&host, &executor).await;
        client_a.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client_a.new_session(&agent).await;
        let client_b = FakeClient::attach(&host, &executor).await;
        client_b.initialize(AGENT_ID).await.expect("initialize");
        client_b
            .resume(&session_id, Value::Null)
            .await
            .expect("resume");
        client_b.take_notifications();

        for (client, message_id) in [(&client_b, "user-1"), (&client_a, "user-2")] {
            let prompt_params = json!({
                "sessionId": session_id,
                "prompt": [{"type": "text", "text": message_id}],
            });
            let prompt = client.request("session/prompt", prompt_params.clone());
            let (request, responder) = agent.next_request().await;
            assert_eq!(request.method(), "session/prompt");
            assert_eq!(request.params(), &prompt_params);
            responder
                .respond(json!({"messageId": message_id}))
                .expect("prompt receipt");
            assert_eq!(
                prompt.await.expect("prompt accepted"),
                json!({"messageId": message_id})
            );
            agent.send_update(&session_id, user_message(message_id, message_id));
            agent.send_update(&session_id, agent_text("Sure"));
            scheduler.run();

            let expected = vec![
                update(&session_id, user_message(message_id, message_id)),
                update(&session_id, agent_text("Sure")),
            ];
            assert_eq!(client_a.take_notifications(), expected);
            assert_eq!(client_b.take_notifications(), expected);
        }
    });
}

#[test]
fn disconnecting_every_client_never_cancels_the_turn() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client_a = FakeClient::attach(&host, &executor).await;
        client_a.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client_a.new_session(&agent).await;
        let client_b = FakeClient::attach(&host, &executor).await;
        client_b.initialize(AGENT_ID).await.expect("initialize");
        client_b
            .resume(&session_id, Value::Null)
            .await
            .expect("resume");

        // Both go away while the agent is still accepting the prompt.
        let prompt = client_a.request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "Go"}]}),
        );
        let (_, responder) = agent.next_request().await;
        drop(client_a);
        drop(client_b);
        scheduler.run();
        responder
            .respond(json!({"messageId": "user-1"}))
            .expect("prompt receipt");
        agent.send_update(&session_id, user_message("user-1", "Go"));
        agent.send_update(&session_id, running());
        agent.send_update(&session_id, agent_text("Going"));
        scheduler.run();
        assert!(
            agent.notifications.is_empty() && agent.requests.is_empty(),
            "nothing may reach the agent when clients go away"
        );
        prompt.await.expect_err("the prompt's client is gone");

        let client_c = FakeClient::attach(&host, &executor).await;
        client_c.initialize(AGENT_ID).await.expect("initialize");
        client_c
            .resume(&session_id, json!({"type": "start"}))
            .await
            .expect("resume");
        assert_eq!(
            client_c.take_notifications(),
            vec![
                update(&session_id, user_message("user-1", "Go")),
                update(&session_id, agent_text("Going")),
                update(&session_id, replay_complete()),
                update(&session_id, running()),
                thread_status(&session_id, "running"),
                empty_message_queue(&session_id),
            ]
        );
    });
}

#[test]
fn closing_a_session_only_detaches_that_client() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client_a = FakeClient::attach(&host, &executor).await;
        client_a.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client_a.new_session(&agent).await;
        let client_b = FakeClient::attach(&host, &executor).await;
        client_b.initialize(AGENT_ID).await.expect("initialize");
        client_b
            .resume(&session_id, Value::Null)
            .await
            .expect("resume");
        client_b.take_notifications();

        client_a
            .request("session/close", json!({"sessionId": session_id}))
            .await
            .expect("close");
        agent.send_update(&session_id, agent_text("Still here"));
        scheduler.run();

        assert!(
            agent.requests.is_empty() && agent.notifications.is_empty(),
            "closing must not reach the agent"
        );
        assert_eq!(client_a.take_notifications(), vec![]);
        assert_eq!(
            client_b.take_notifications(),
            vec![update(&session_id, agent_text("Still here"))]
        );
    });
}

#[test]
fn session_list_reports_each_threads_status_without_a_replay() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client_a = FakeClient::attach(&host, &executor).await;
        client_a.initialize(AGENT_ID).await.expect("initialize");
        let working = client_a.new_session_with_id(&agent, "working").await;
        let finished = client_a.new_session_with_id(&agent, "finished").await;
        agent.send_raw_update(
            &working,
            json!({"sessionUpdate": "session_info_update", "title": "Parser refactor"}),
        );
        agent.send_update(&working, user_message("user-1", "Refactor"));
        agent.send_update(&working, running());
        agent.send_update(&finished, running());
        agent.send_update(&finished, idle(acp::StopReason::EndTurn));
        scheduler.run();

        let client_b = FakeClient::attach(&host, &executor).await;
        client_b.initialize(AGENT_ID).await.expect("initialize");
        let sessions = client_b
            .request("session/list", json!({}))
            .await
            .expect("session list");
        assert_eq!(
            sessions,
            json!({"sessions": [
                {
                    "sessionId": "working",
                    "cwd": "/project",
                    "title": "Parser refactor",
                    "updatedAt": TEST_START_TIME,
                    "archived": false,
                    "_meta": {"zed": {"status": "running", "createdAt": TEST_START_TIME}},
                },
                {
                    "sessionId": "finished",
                    "cwd": "/project",
                    "updatedAt": TEST_START_TIME,
                    "archived": false,
                    "_meta": {"zed": {"status": "stopped", "createdAt": TEST_START_TIME}},
                },
            ]})
        );
        assert_eq!(client_b.take_notifications(), vec![]);
        assert!(
            agent.requests.is_empty(),
            "the Host answers from its records"
        );
    });
}

#[test]
fn resuming_from_the_last_turns_replays_exactly_those_then_live_updates() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client_a = FakeClient::attach(&host, &executor).await;
        client_a.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client_a.new_session(&agent).await;
        for turn in 0..5 {
            agent.play_turn(&session_id, turn);
        }
        scheduler.run();

        let client_b = FakeClient::attach(&host, &executor).await;
        client_b.initialize(AGENT_ID).await.expect("initialize");
        let response = client_b
            .resume(
                &session_id,
                json!({"type": LAST_TURNS_REPLAY_CURSOR, "count": 2}),
            )
            .await
            .expect("resume");
        assert_eq!(
            response["_meta"]["zed"]["replay"],
            json!({"fromTurn": 3, "turnCount": 5})
        );
        let mut expected = turn_updates(&session_id, 3);
        expected.extend(turn_updates(&session_id, 4));
        expected.extend([
            update(&session_id, replay_complete()),
            update(&session_id, idle(acp::StopReason::EndTurn)),
            thread_status(&session_id, "stopped"),
            empty_message_queue(&session_id),
        ]);
        assert_eq!(client_b.take_notifications(), expected);

        agent.send_update(&session_id, user_message("user-5", "Question 5"));
        scheduler.run();
        assert_eq!(
            client_b.take_notifications(),
            vec![update(&session_id, user_message("user-5", "Question 5"))]
        );
    });
}

#[test]
fn resuming_from_an_earlier_turn_replays_the_earlier_turns_in_order() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        for turn in 0..5 {
            agent.play_turn(&session_id, turn);
        }
        scheduler.run();
        client.take_notifications();

        let response = client
            .resume(&session_id, json!({"type": TURN_REPLAY_CURSOR, "turn": 1}))
            .await
            .expect("resume");
        assert_eq!(
            response["_meta"]["zed"]["replay"],
            json!({"fromTurn": 1, "turnCount": 5})
        );
        let replayed = client.take_notifications();
        let expected = (1..5)
            .flat_map(|turn| turn_updates(&session_id, turn))
            .collect::<Vec<_>>();
        assert_eq!(replayed[..expected.len()], expected[..]);

        let error = client
            .resume(&session_id, json!({"type": "_elsewhere/cursor"}))
            .await
            .expect_err("an unknown cursor");
        assert_eq!(error.code, agent_client_protocol::ErrorCode::INVALID_PARAMS);
    });
}

#[test]
fn a_page_of_history_keeps_the_state_set_before_it() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client_a = FakeClient::attach(&host, &executor).await;
        client_a.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client_a
            .new_session_with_response(
                &agent,
                json!({"sessionId": "session-1", "configOptions": [mode_option("default")]}),
            )
            .await;

        let mode = json!({"sessionUpdate": "config_option_update", "configOptions": [mode_option("plan")]});
        let commands = json!({
            "sessionUpdate": "available_commands_update",
            "availableCommands": [{"name": "review", "description": "Review the changes"}],
            "futureField": true,
        });
        let plan = |status: &str| {
            json!({"sessionUpdate": "plan_update", "plan": {
                "type": "items",
                "planId": "plan-1",
                "entries": [{"content": "Fix the parser", "priority": "high", "status": status}],
            }})
        };
        let title = json!({"sessionUpdate": "session_info_update", "title": "Parser refactor"});
        agent.play_turn(&session_id, 0);
        agent.send_update(&session_id, user_message("user-1", "Plan it"));
        agent.send_raw_update(&session_id, mode.clone());
        agent.send_raw_update(&session_id, commands.clone());
        agent.send_raw_update(&session_id, plan("pending"));
        agent.send_raw_update(&session_id, title.clone());
        for turn in 2..41 {
            agent.play_turn(&session_id, turn);
        }
        agent.send_raw_update(&session_id, plan("completed"));
        agent.send_update(&session_id, running());
        scheduler.run();

        let client_b = FakeClient::attach(&host, &executor).await;
        client_b.initialize(AGENT_ID).await.expect("initialize");
        let response = client_b
            .resume(&session_id, json!({"type": TURN_REPLAY_CURSOR, "turn": 40}))
            .await
            .expect("resume");

        let mut expected = turn_updates(&session_id, 40);
        expected.extend([
            update_raw(&session_id, plan("completed")),
            update(&session_id, replay_complete()),
            update_raw(&session_id, mode),
            update_raw(&session_id, commands.clone()),
            update_raw(&session_id, plan("completed")),
            update_raw(&session_id, title),
            update(&session_id, running()),
            thread_status(&session_id, "running"),
            empty_message_queue(&session_id),
        ]);
        assert_eq!(client_b.take_notifications(), expected);
        assert_eq!(
            response,
            json!({
                "configOptions": [mode_option("plan")],
                "availableCommands": commands["availableCommands"],
                "_meta": {"zed": {"replay": {"fromTurn": 40, "turnCount": 41}}},
            })
        );
    });
}

fn mode_option(current: &str) -> Value {
    json!({
        "configId": "mode",
        "name": "Mode",
        "category": "mode",
        "type": "select",
        "currentValue": current,
        "options": [{"value": "default", "name": "Default"}, {"value": "plan", "name": "Plan"}],
    })
}

/// What `FakeAgent::play_turn` sends that a replay includes.
fn turn_updates(session_id: &str, turn: usize) -> Vec<(String, Value)> {
    vec![
        update(
            session_id,
            user_message(&format!("user-{turn}"), &format!("Question {turn}")),
        ),
        update(session_id, agent_text(&format!("Answer {turn}"))),
    ]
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

fn user_message(message_id: &str, text: &str) -> acp::SessionUpdate {
    acp::SessionUpdate::UserMessage(acp::UserMessage::new(message_id).content(vec![text.into()]))
}

fn replay_complete() -> acp::SessionUpdate {
    acp::SessionUpdate::ReplayComplete(acp::ReplayComplete::new())
}

fn update(session_id: &str, update: acp::SessionUpdate) -> (String, Value) {
    ("session/update".into(), update_json(session_id, update))
}

fn update_raw(session_id: &str, update: Value) -> (String, Value) {
    (
        "session/update".into(),
        json!({"sessionId": session_id, "update": update}),
    )
}

fn thread_status(session_id: &str, status: &str) -> (String, Value) {
    (
        "_zed/thread_status".into(),
        json!({"sessionId": session_id, "status": status}),
    )
}

/// The `_zed/message_queue` a client Attaching to a Thread with nothing
/// queued gets.
fn empty_message_queue(session_id: &str) -> (String, Value) {
    (
        "_zed/message_queue".into(),
        json!({"sessionId": session_id, "messages": [], "paused": false}),
    )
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
        let mcp = acp::McpCapabilities::new()
            .stdio(acp::McpStdioCapabilities::new())
            .http(acp::McpHttpCapabilities::new());
        Self::launch_with_capabilities(
            launcher,
            executor,
            acp::AgentCapabilities::new().session(acp::SessionCapabilities::new().mcp(mcp)),
        )
        .await
    }

    async fn launch_with_capabilities(
        launcher: &TestLauncher,
        executor: &BackgroundExecutor,
        capabilities: acp::AgentCapabilities,
    ) -> Self {
        let (host_end, agent_end) = Channel::duplex();
        let (request_sender, requests) = async_channel::unbounded();
        let (notification_sender, notifications) = async_channel::unbounded();
        let (connection_sender, connection) = oneshot::channel();
        let task = executor.spawn(async move {
            let result = Agent
                .v2()
                .on_receive_request(
                    async move |_: acp::InitializeRequest,
                                responder: Responder<acp::InitializeResponse>,
                                _| {
                        responder.respond(
                            acp::InitializeResponse::new(
                                ProtocolVersion::V2,
                                acp::Implementation::new("fake-agent", "1"),
                            )
                            .capabilities(capabilities.clone()),
                        )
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

    fn send_raw_update(&self, session_id: &str, update: Value) {
        self.notify(
            "session/update",
            json!({"sessionId": session_id, "update": update}),
        );
    }

    /// Sends one whole turn, as `turn_updates` and the state updates around
    /// it.
    fn play_turn(&self, session_id: &str, turn: usize) {
        self.send_update(
            session_id,
            user_message(&format!("user-{turn}"), &format!("Question {turn}")),
        );
        self.send_update(session_id, running());
        self.send_update(session_id, agent_text(&format!("Answer {turn}")));
        self.send_update(session_id, idle(acp::StopReason::EndTurn));
    }
}

/// A client Attached to the Host, playing Zed.
struct FakeClient {
    connection: v2::ConnectionTo<Agent>,
    executor: BackgroundExecutor,
    requests: async_channel::Receiver<(UntypedMessage, Responder)>,
    notifications: async_channel::Receiver<UntypedMessage>,
    /// What reached the client, in order: `request <method>`,
    /// `notification <method>`, and the responses `request_in_order` waits
    /// for as `response <method>`.
    received: Arc<Mutex<Vec<String>>>,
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
        let received = Arc::new(Mutex::new(Vec::new()));
        let task = executor.spawn({
            let received = received.clone();
            async move {
                let result = Client
                    .v2()
                    .on_receive_dispatch(
                        async move |dispatch: v2::Dispatch, _: v2::ConnectionTo<Agent>| {
                            match dispatch {
                                Dispatch::Request(request, responder) => {
                                    received
                                        .lock()
                                        .push(format!("request {}", request.method()));
                                    request_sender
                                        .try_send((request, responder))
                                        .expect("request receiver");
                                }
                                Dispatch::Notification(notification) => {
                                    received
                                        .lock()
                                        .push(format!("notification {}", notification.method()));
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
            }
        });
        Self {
            connection: connection.await.expect("fake client connection"),
            executor: executor.clone(),
            requests,
            notifications,
            received,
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
        self.new_session_with_id(agent, "session-1").await
    }

    async fn new_session_with_id(&self, agent: &FakeAgent, session_id: &str) -> String {
        self.new_session_with_response(agent, json!({"sessionId": session_id}))
            .await
    }

    async fn new_session_with_response(&self, agent: &FakeAgent, agent_response: Value) -> String {
        let response = self.request("session/new", json!({"cwd": "/project", "mcpServers": []}));
        let (request, responder) = agent.next_request().await;
        assert_eq!(request.method(), "session/new");
        responder
            .respond(agent_response)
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

    /// Like `request`, but notes the response in `received` before the
    /// client handles anything that arrives after it.
    fn request_in_order(&self, method: &str, params: Value) -> Task<Result<Value, Error>> {
        let (sender, response) = oneshot::channel();
        let received = self.received.clone();
        let response_name = format!("response {method}");
        self.connection
            .prepare_request(UntypedMessage::new(method, params).expect("message"))
            .on_receiving_result(async move |result| {
                received.lock().push(response_name);
                sender.send(result).ok();
                Ok(())
            })
            .expect("send request");
        self.executor
            .spawn(async move { response.await.expect("response") })
    }

    fn notify(&self, method: &str, params: Value) {
        self.connection
            .send_notification(UntypedMessage::new(method, params).expect("message"))
            .expect("send notification");
    }

    fn resume(&self, session_id: &str, replay_from: Value) -> Task<Result<Value, Error>> {
        self.request(
            "session/resume",
            json!({"sessionId": session_id, "cwd": "/project", "replayFrom": replay_from}),
        )
    }

    /// Every notification the client has received and not taken yet.
    fn take_notifications(&self) -> Vec<(String, Value)> {
        let mut notifications = Vec::new();
        while let Ok(notification) = self.notifications.try_recv() {
            notifications.push(notification.into_parts());
        }
        notifications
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

    /// The next `count` session updates, skipping the Host's Thread status
    /// and queue notifications in between.
    async fn next_updates(&self, count: usize) -> Vec<Value> {
        let mut updates = Vec::new();
        while updates.len() < count {
            let (method, params) = self.next_notification().await;
            if method == "_zed/thread_status" || method == "_zed/message_queue" {
                continue;
            }
            assert_eq!(method, "session/update");
            updates.push(params);
        }
        updates
    }
}
