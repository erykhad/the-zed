use super::*;
use crate::records::Records;
use agent_client_protocol::RequestCancellationHandle;
use std::time::Duration;

#[test]
fn a_permission_request_raised_while_detached_is_answered_by_the_next_client() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client_a = FakeClient::attach(&host, &executor).await;
        client_a.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client_a.new_session(&agent).await;
        drop(client_a);
        scheduler.run();

        let permission = AgentRequest::send(
            &agent,
            &executor,
            "session/request_permission",
            permission_params(&session_id),
        );
        scheduler.run();
        assert!(permission.answer().is_none(), "nobody could answer yet");

        let client_b = FakeClient::attach(&host, &executor).await;
        client_b.initialize(AGENT_ID).await.expect("initialize");
        let resume = client_b.request_in_order(
            "session/resume",
            json!({"sessionId": session_id, "cwd": "/project"}),
        );
        let (request, responder) = client_b.next_request().await;
        resume.await.expect("resume");
        assert_eq!(request.method(), "session/request_permission");
        let mut expected = permission_params(&session_id);
        expected["_meta"] = json!({"zed": {"requestId": request_id(&request)}});
        assert_eq!(request.params(), &expected);
        assert_eq!(
            client_b.received.lock()[..].last_chunk::<2>(),
            Some(&[
                "response session/resume".to_string(),
                "request session/request_permission".to_string(),
            ]),
            "a held prompt is asked only after the resume response"
        );

        responder
            .respond(selected("allow"))
            .expect("answer permission");
        scheduler.run();
        assert_eq!(
            permission.answer().map(Result::ok),
            Some(Some(selected("allow")))
        );
    });
}

#[test]
fn session_list_shows_a_thread_as_waiting_while_a_prompt_is_held() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client_a = FakeClient::attach(&host, &executor).await;
        client_a.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client_a.new_session(&agent).await;
        drop(client_a);
        let _permission = AgentRequest::send(
            &agent,
            &executor,
            "session/request_permission",
            permission_params(&session_id),
        );
        scheduler.run();

        let client_b = FakeClient::attach(&host, &executor).await;
        client_b.initialize(AGENT_ID).await.expect("initialize");
        assert_eq!(list_status(&client_b).await, "waiting_for_you");

        client_b
            .resume(&session_id, Value::Null)
            .await
            .expect("resume");
        assert!(client_b.take_notifications().ends_with(&[
            thread_status(&session_id, "waiting_for_you"),
            empty_message_queue(&session_id),
        ]));
        let (_, responder) = client_b.next_request().await;
        responder
            .respond(selected("allow"))
            .expect("answer permission");
        scheduler.run();
        assert_eq!(
            client_b.take_notifications(),
            vec![thread_status(&session_id, "stopped")]
        );
        assert_eq!(list_status(&client_b).await, "stopped");
    });
}

#[test]
fn the_first_answer_wins_and_the_prompt_is_withdrawn_from_other_clients() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let (client_a, client_b, session_id) = two_attached_clients(&host, &agent, &executor).await;

        let permission = AgentRequest::send(
            &agent,
            &executor,
            "session/request_permission",
            permission_params(&session_id),
        );
        let (request_a, responder_a) = client_a.next_request().await;
        let (_, responder_b) = client_b.next_request().await;
        responder_b
            .respond(selected("allow"))
            .expect("answer permission");
        scheduler.run();

        assert_eq!(
            permission.answer().map(Result::ok),
            Some(Some(selected("allow")))
        );
        assert!(
            responder_a.cancellation().is_cancelled(),
            "the other client's request is cancelled"
        );
        assert_eq!(
            without_cancel_requests(client_a.take_notifications()),
            vec![
                thread_status(&session_id, "waiting_for_you"),
                (
                    "_zed/permission_withdrawn".into(),
                    json!({
                        "sessionId": session_id,
                        "toolCallId": "call-1",
                        "requestId": request_id(&request_a),
                    })
                ),
                thread_status(&session_id, "stopped"),
            ]
        );
        assert_eq!(
            client_b.take_notifications(),
            vec![
                thread_status(&session_id, "waiting_for_you"),
                thread_status(&session_id, "stopped"),
            ]
        );
    });
}

#[test]
fn a_client_dismissing_a_prompt_leaves_it_open_on_the_others() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let (client_a, client_b, session_id) = two_attached_clients(&host, &agent, &executor).await;

        let permission = AgentRequest::send(
            &agent,
            &executor,
            "session/request_permission",
            permission_params(&session_id),
        );
        let (_, responder_a) = client_a.next_request().await;
        let (_, responder_b) = client_b.next_request().await;
        responder_a
            .respond(json!({"outcome": {"outcome": "cancelled"}}))
            .expect("dismiss permission");
        scheduler.run();
        assert!(permission.answer().is_none(), "a dismissal isn't an answer");
        assert!(!responder_b.cancellation().is_cancelled());
        assert_eq!(
            client_b.take_notifications(),
            vec![thread_status(&session_id, "waiting_for_you")]
        );

        responder_b
            .respond(selected("deny"))
            .expect("answer permission");
        scheduler.run();
        assert_eq!(
            permission.answer().map(Result::ok),
            Some(Some(selected("deny")))
        );
    });
}

#[test]
fn elicitations_are_held_and_the_first_answer_wins() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        drop(client);
        let question = AgentRequest::send(
            &agent,
            &executor,
            "elicitation/create",
            question_params(&session_id),
        );
        scheduler.run();

        let mut clients = Vec::new();
        for _ in 0..2 {
            let client = FakeClient::attach(&host, &executor).await;
            client.initialize(AGENT_ID).await.expect("initialize");
            let resume = client.request_in_order(
                "session/resume",
                json!({"sessionId": session_id, "cwd": "/project"}),
            );
            let (request, responder) = client.next_request().await;
            resume.await.expect("resume");
            assert_eq!(request.method(), "elicitation/create");
            assert_eq!(request.params()["message"], json!("Which branch?"));
            assert_eq!(
                client.received.lock().last().map(String::as_str),
                Some("request elicitation/create")
            );
            clients.push((client, responder));
        }
        assert_eq!(list_status(&clients[0].0).await, "waiting_for_you");
        let (_client_b, responder_b) = clients.pop().expect("client b");
        let (client_a, responder_a) = clients.pop().expect("client a");

        responder_a
            .respond(json!({"action": "cancel"}))
            .expect("dismiss question");
        scheduler.run();
        assert!(question.answer().is_none(), "a dismissal isn't an answer");

        let accepted = json!({"action": "accept", "content": {"branch": "main"}});
        responder_b
            .respond(accepted.clone())
            .expect("answer question");
        scheduler.run();
        assert_eq!(question.answer().map(Result::ok), Some(Some(accepted)));
        assert_eq!(list_status(&client_a).await, "stopped");
    });
}

#[test]
fn a_prompt_nobody_answers_for_seven_days_is_declined() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        drop(client);
        let permission = AgentRequest::send(
            &agent,
            &executor,
            "session/request_permission",
            permission_params(&session_id),
        );
        let question = AgentRequest::send(
            &agent,
            &executor,
            "elicitation/create",
            question_params(&session_id),
        );
        scheduler.run();

        scheduler.advance_clock(PROMPT_EXPIRY - Duration::from_secs(1));
        scheduler.run();
        assert!(permission.answer().is_none() && question.answer().is_none());

        scheduler.advance_clock(Duration::from_secs(1));
        scheduler.run();
        assert_eq!(
            permission.answer().map(Result::ok),
            Some(Some(selected("deny")))
        );
        assert_eq!(
            question.answer().map(Result::ok),
            Some(Some(json!({"action": "decline"})))
        );
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        assert_eq!(list_status(&client).await, "stopped");
    });
}

#[test]
fn a_held_prompt_keeps_the_host_up_until_it_expires() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let exit = host.wait_for_exit(ExitRules::default());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        drop(client);
        let permission = AgentRequest::send(
            &agent,
            &executor,
            "session/request_permission",
            permission_params(&session_id),
        );
        scheduler.run();

        scheduler.advance_clock(PROMPT_EXPIRY - Duration::from_secs(1));
        scheduler.run();
        assert!(
            !exit.is_ready(),
            "a prompt waiting for you keeps the Host up"
        );

        scheduler.advance_clock(Duration::from_secs(1));
        scheduler.run();
        assert!(permission.answer().is_some());
        scheduler.advance_clock(IDLE_TIMEOUT);
        scheduler.run();
        assert_eq!(exit.await, ExitReason::Idle);
    });
}

#[test]
fn stop_cancels_held_prompts_and_withdraws_them_everywhere() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let (client_a, client_b, session_id) = two_attached_clients(&host, &agent, &executor).await;
        let permission = AgentRequest::send(
            &agent,
            &executor,
            "session/request_permission",
            permission_params(&session_id),
        );
        let (request_a, responder_a) = client_a.next_request().await;
        let _permission_b = client_b.next_request().await;
        let question = AgentRequest::send(
            &agent,
            &executor,
            "elicitation/create",
            question_params(&session_id),
        );
        let (_, question_responder_a) = client_a.next_request().await;
        let _question_b = client_b.next_request().await;
        client_a.take_notifications();

        client_b.notify("session/cancel", json!({"sessionId": session_id}));
        let cancel = agent.next_notification().await;
        assert_eq!(cancel.method(), "session/cancel");
        scheduler.run();

        assert_eq!(
            permission.answer().map(Result::ok),
            Some(Some(json!({"outcome": {"outcome": "cancelled"}})))
        );
        assert_eq!(
            question.answer().map(Result::ok),
            Some(Some(json!({"action": "cancel"})))
        );
        assert!(responder_a.cancellation().is_cancelled());
        assert!(question_responder_a.cancellation().is_cancelled());
        assert_eq!(
            without_cancel_requests(client_a.take_notifications()),
            vec![
                (
                    "_zed/message_queue".into(),
                    json!({"sessionId": session_id, "messages": [], "paused": true}),
                ),
                (
                    "_zed/permission_withdrawn".into(),
                    json!({
                        "sessionId": session_id,
                        "toolCallId": "call-1",
                        "requestId": request_id(&request_a),
                    })
                ),
                thread_status(&session_id, "stopped"),
            ]
        );
    });
}

#[test]
fn a_prompt_the_agent_cancels_is_withdrawn_everywhere() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let (client_a, client_b, session_id) = two_attached_clients(&host, &agent, &executor).await;
        let permission = AgentRequest::send(
            &agent,
            &executor,
            "session/request_permission",
            permission_params(&session_id),
        );
        let (_, responder_a) = client_a.next_request().await;
        let (_, responder_b) = client_b.next_request().await;

        permission.cancellation.cancel().expect("cancel");
        scheduler.run();

        assert_eq!(
            permission.answer().map(Result::ok),
            Some(Some(json!({"outcome": {"outcome": "cancelled"}})))
        );
        assert!(responder_a.cancellation().is_cancelled());
        assert!(responder_b.cancellation().is_cancelled());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        assert_eq!(list_status(&client).await, "stopped");
    });
}

#[test]
fn a_message_needing_sign_in_is_sent_after_authenticate() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        let message = prompt_params(&session_id, "Refactor");
        fail_with_auth_required(&client, &agent, message.clone()).await;
        scheduler.run();
        assert_eq!(
            client.take_notifications(),
            vec![
                thread_status(&session_id, "needs_sign_in"),
                queued_refactor(&session_id, true),
            ],
            "the message waits at the front of the paused queue"
        );
        assert_eq!(list_status(&client).await, "needs_sign_in");

        let login = client.request("auth/login", json!({"methodId": "claude-login"}));
        let (request, responder) = agent.next_request().await;
        assert_eq!(request.method(), "auth/login");
        responder.respond(json!({})).expect("login response");
        login.await.expect("login");

        let (resent, responder) = agent.next_request().await;
        assert_eq!(resent.method(), "session/prompt");
        assert_eq!(resent.params(), &message);
        responder
            .respond(json!({"messageId": "user-1"}))
            .expect("prompt receipt");
        scheduler.run();
        assert_eq!(
            client.take_notifications(),
            vec![
                thread_status(&session_id, "stopped"),
                queued_refactor(&session_id, false),
                (
                    "_zed/message_queue".into(),
                    json!({"sessionId": session_id, "messages": [], "paused": false}),
                ),
            ]
        );
    });
}

#[test]
fn signed_in_resumes_a_message_needing_sign_in_without_authenticate() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        let message = prompt_params(&session_id, "Refactor");
        fail_with_auth_required(&client, &agent, message.clone()).await;

        client
            .request(SIGNED_IN_METHOD, json!({}))
            .await
            .expect("signed in");
        let (resent, _) = agent.next_request().await;
        assert_eq!(resent.method(), "session/prompt");
        assert_eq!(resent.params(), &message);
        assert!(agent.requests.is_empty(), "nothing else reaches the agent");
    });
}

#[test]
fn the_next_message_sends_a_message_needing_sign_in_first() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        let failed = prompt_params(&session_id, "Refactor");
        fail_with_auth_required(&client, &agent, failed.clone()).await;

        let next = prompt_params(&session_id, "Then test it");
        let _prompt = client.request("session/prompt", next.clone());
        let (first, responder) = agent.next_request().await;
        assert_eq!(first.params(), &failed);
        responder
            .respond(json!({"messageId": "user-1"}))
            .expect("prompt receipt");
        agent.send_update(&session_id, running());
        scheduler.run();
        assert!(
            agent.requests.is_empty(),
            "the next message waits in the queue for the turn to end"
        );
        agent.send_update(&session_id, idle(acp::StopReason::EndTurn));
        let (second, _) = agent.next_request().await;
        assert_eq!(second.params(), &next);
        scheduler.run();
    });
}

#[test]
fn subagent_traffic_reaches_the_root_threads_clients_and_its_replay() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client_a = FakeClient::attach(&host, &executor).await;
        client_a.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client_a.new_session(&agent).await;

        let announcement =
            json!({"sessionUpdate": "subagent_update", "sessionId": "child", "title": "Explore"});
        agent.send_update(&session_id, user_message("user-1", "Explore"));
        agent.send_raw_update(&session_id, announcement.clone());
        agent.send_update("child", agent_text("Looking"));
        agent.send_update("child", running());
        scheduler.run();
        assert_eq!(
            client_a.take_notifications(),
            vec![
                update(&session_id, user_message("user-1", "Explore")),
                update_raw(&session_id, announcement.clone()),
                update("child", agent_text("Looking")),
                update("child", running()),
            ],
            "a subagent's state isn't its root Thread's"
        );

        drop(client_a);
        let permission = AgentRequest::send(
            &agent,
            &executor,
            "session/request_permission",
            permission_params("child"),
        );
        scheduler.run();

        let client_b = FakeClient::attach(&host, &executor).await;
        client_b.initialize(AGENT_ID).await.expect("initialize");
        assert_eq!(list_status(&client_b).await, "waiting_for_you");
        let resume = client_b.resume(&session_id, json!({"type": "start"}));
        let (request, responder) = client_b.next_request().await;
        resume.await.expect("resume");
        assert_eq!(
            client_b.take_notifications()[..3],
            [
                update(&session_id, user_message("user-1", "Explore")),
                update_raw(&session_id, announcement),
                update("child", agent_text("Looking")),
            ]
        );
        assert_eq!(request.params()["sessionId"], json!("child"));
        responder
            .respond(selected("allow"))
            .expect("answer permission");
        scheduler.run();
        assert_eq!(
            permission.answer().map(Result::ok),
            Some(Some(selected("allow")))
        );
    });
}

#[test]
fn a_page_of_history_announces_the_subagents_whose_traffic_it_replays() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;

        agent.play_turn(&session_id, 0);
        agent.send_update(&session_id, user_message("user-1", "Explore"));
        agent.send_raw_update(
            &session_id,
            json!({"sessionUpdate": "subagent_update", "sessionId": "child", "title": "Explore"}),
        );
        agent.send_raw_update(
            &session_id,
            json!({"sessionUpdate": "subagent_update", "sessionId": "finished", "title": "Done"}),
        );
        agent.send_raw_update(
            "child",
            json!({"sessionUpdate": "subagent_update", "sessionId": "grandchild"}),
        );
        agent.send_raw_update(
            &session_id,
            json!({"sessionUpdate": "subagent_update", "sessionId": "child", "description": "Reads the code"}),
        );
        agent.send_update(&session_id, user_message("user-2", "More"));
        agent.send_update("child", agent_text("Still looking"));
        agent.send_update("grandchild", agent_text("Deeper"));
        scheduler.run();
        client.take_notifications();

        client
            .resume(
                &session_id,
                json!({"type": crate::TURN_REPLAY_CURSOR, "turn": 2}),
            )
            .await
            .expect("resume");
        assert_eq!(
            client.take_notifications()[..5],
            [
                update_raw(
                    &session_id,
                    json!({
                        "sessionUpdate": "subagent_update",
                        "sessionId": "child",
                        "title": "Explore",
                        "description": "Reads the code",
                    })
                ),
                update_raw(
                    "child",
                    json!({"sessionUpdate": "subagent_update", "sessionId": "grandchild"})
                ),
                update(&session_id, user_message("user-2", "More")),
                update("child", agent_text("Still looking")),
                update("grandchild", agent_text("Deeper")),
            ]
        );
    });
}

#[test]
fn subagent_traffic_is_restored_with_its_root_thread_after_a_restart() {
    let database = tempfile::tempdir().expect("temporary folder");
    let database = database.path().join("host.db");
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let records = Records::open_for_tests(&database)
            .await
            .expect("open records");
        let host =
            Host::with_records(executor.clone(), launcher.clone(), records).expect("load records");
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        let announcement = json!({"sessionUpdate": "subagent_update", "sessionId": "child"});
        agent.send_update(&session_id, user_message("user-0", "Explore"));
        agent.send_raw_update(&session_id, announcement.clone());
        agent.send_update("child", user_message("child-0", "Look around"));
        agent.send_update("child", agent_text("Looking"));
        scheduler.run();
        drop(client);
        drop(agent);
        drop(host);
        scheduler.run();

        let records = Records::open_for_tests(&database)
            .await
            .expect("open records");
        let host = Host::with_records(executor.clone(), TestLauncher::new(), records)
            .expect("load records");
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let response = client
            .resume(&session_id, json!({"type": "start"}))
            .await
            .expect("resume");
        assert_eq!(
            response["_meta"]["zed"]["replay"],
            json!({"fromTurn": 0, "turnCount": 1}),
            "a subagent's message doesn't start a turn of its root Thread"
        );
        assert_eq!(
            client.take_notifications()[..4],
            [
                update(&session_id, user_message("user-0", "Explore")),
                update_raw(&session_id, announcement),
                update("child", user_message("child-0", "Look around")),
                update("child", agent_text("Looking")),
            ]
        );
    });
}

/// An agent's request to the Host, whose answer the test reads later.
struct AgentRequest {
    result: Arc<Mutex<Option<Result<Value, Error>>>>,
    cancellation: RequestCancellationHandle,
    _task: Task<()>,
}

impl AgentRequest {
    fn send(agent: &FakeAgent, executor: &BackgroundExecutor, method: &str, params: Value) -> Self {
        let request = agent
            .connection
            .send_request(UntypedMessage::new(method, params).expect("message"));
        let cancellation = request.cancellation_handle();
        let result = Arc::new(Mutex::new(None));
        let task = executor.spawn({
            let result = result.clone();
            async move {
                let answer = request.block_task().await;
                *result.lock() = Some(answer);
            }
        });
        Self {
            result,
            cancellation,
            _task: task,
        }
    }

    fn answer(&self) -> Option<Result<Value, Error>> {
        self.result.lock().take()
    }
}

async fn two_attached_clients(
    host: &Host,
    agent: &FakeAgent,
    executor: &BackgroundExecutor,
) -> (FakeClient, FakeClient, String) {
    let client_a = FakeClient::attach(host, executor).await;
    client_a.initialize(AGENT_ID).await.expect("initialize");
    let session_id = client_a.new_session(agent).await;
    let client_b = FakeClient::attach(host, executor).await;
    client_b.initialize(AGENT_ID).await.expect("initialize");
    client_b
        .resume(&session_id, Value::Null)
        .await
        .expect("resume");
    client_b.take_notifications();
    (client_a, client_b, session_id)
}

/// The client sends `message`, and the agent refuses it until sign-in.
async fn fail_with_auth_required(client: &FakeClient, agent: &FakeAgent, message: Value) {
    let prompt = client.request("session/prompt", message);
    let (_, responder) = agent.next_request().await;
    responder
        .respond_with_error(Error::new(-32000, "Authentication required"))
        .expect("refuse prompt");
    let error = prompt.await.expect_err("the prompt needs sign-in");
    assert_eq!(error.code, agent_client_protocol::ErrorCode::from(-32000));
}

/// The queue holding the message `fail_with_auth_required` sent.
fn queued_refactor(session_id: &str, paused: bool) -> (String, Value) {
    (
        "_zed/message_queue".into(),
        json!({
            "sessionId": session_id,
            "messages": [{"id": 0, "content": [{"type": "text", "text": "Refactor"}]}],
            "paused": paused,
        }),
    )
}

async fn list_status(client: &FakeClient) -> String {
    let sessions = client
        .request("session/list", json!({}))
        .await
        .expect("session list");
    sessions["sessions"][0]["_meta"]["zed"]["status"]
        .as_str()
        .expect("status")
        .to_string()
}

fn permission_params(session_id: &str) -> Value {
    json!({
        "sessionId": session_id,
        "title": "Run `cargo test`?",
        "subject": {
            "type": "tool_call",
            "toolCall": {"toolCallId": "call-1", "title": "cargo test"},
        },
        "options": [
            {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
            {"optionId": "deny", "name": "Deny", "kind": "reject_once"},
        ],
    })
}

fn question_params(session_id: &str) -> Value {
    json!({
        "sessionId": session_id,
        "mode": "form",
        "requestedSchema": {"type": "object", "properties": {"branch": {"type": "string"}}},
        "message": "Which branch?",
    })
}

fn prompt_params(session_id: &str, text: &str) -> Value {
    json!({"sessionId": session_id, "prompt": [{"type": "text", "text": text}]})
}

fn selected(option_id: &str) -> Value {
    json!({"outcome": {"outcome": "selected", "optionId": option_id}})
}

fn request_id(request: &UntypedMessage) -> Value {
    request.params()["_meta"]["zed"]["requestId"].clone()
}

fn without_cancel_requests(notifications: Vec<(String, Value)>) -> Vec<(String, Value)> {
    notifications
        .into_iter()
        .filter(|(method, _)| method != "$/cancel_request")
        .collect()
}
