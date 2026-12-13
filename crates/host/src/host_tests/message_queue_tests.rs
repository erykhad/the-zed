use super::*;
use std::time::Duration;

#[test]
fn messages_queued_during_a_turn_are_sent_in_order_after_it_ends_with_nothing_attached() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        start_turn(&client, &agent, &session_id, "first").await;

        for (id, text) in [(0, "second"), (1, "third")] {
            assert_eq!(
                client
                    .request("session/prompt", prompt_params(&session_id, text))
                    .await
                    .expect("queued"),
                queued_receipt(id)
            );
        }
        scheduler.run();
        assert!(
            agent.requests.is_empty(),
            "a busy Thread's messages wait in the queue"
        );
        assert_eq!(
            client.take_queue_updates(),
            vec![
                message_queue(&session_id, &[(0, "second")], false),
                message_queue(&session_id, &[(0, "second"), (1, "third")], false),
            ]
        );

        drop(client);
        agent.send_update(&session_id, idle(acp::StopReason::EndTurn));
        for (turn, text) in [(1, "second"), (2, "third")] {
            let (request, responder) = agent.next_request().await;
            assert_eq!(request.method(), "session/prompt");
            assert_eq!(request.params(), &prompt_params(&session_id, text));
            responder
                .respond(json!({"messageId": format!("user-{turn}")}))
                .expect("prompt receipt");
            agent.send_update(&session_id, user_message(&format!("user-{turn}"), text));
            agent.send_update(&session_id, running());
            scheduler.run();
            assert!(
                agent.requests.is_empty(),
                "the next message waits for the turn to end"
            );
            agent.send_update(&session_id, idle(acp::StopReason::EndTurn));
        }
        scheduler.run();
        assert!(agent.requests.is_empty(), "the queue is empty");
    });
}

#[test]
fn a_second_client_sees_the_same_queue_and_its_edits_reach_the_first() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client_a = FakeClient::attach(&host, &executor).await;
        client_a.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client_a.new_session(&agent).await;
        start_turn(&client_a, &agent, &session_id, "first").await;
        for text in ["second", "third"] {
            client_a
                .request("session/prompt", prompt_params(&session_id, text))
                .await
                .expect("queued");
        }

        let client_b = FakeClient::attach(&host, &executor).await;
        client_b.initialize(AGENT_ID).await.expect("initialize");
        client_b
            .resume(&session_id, Value::Null)
            .await
            .expect("resume");
        assert_eq!(
            client_b.take_queue_updates(),
            vec![message_queue(
                &session_id,
                &[(0, "second"), (1, "third")],
                false
            )],
            "a client Attaching sees the queue"
        );
        scheduler.run();
        client_a.take_notifications();

        client_b
            .request(
                EDIT_QUEUED_MESSAGE_METHOD,
                json!({
                    "sessionId": session_id,
                    "id": 1,
                    "content": [{"type": "text", "text": "third, edited"}],
                }),
            )
            .await
            .expect("edit");
        client_b
            .request(
                REMOVE_QUEUED_MESSAGE_METHOD,
                json!({"sessionId": session_id, "id": 0}),
            )
            .await
            .expect("remove");
        scheduler.run();
        let expected = vec![
            message_queue(&session_id, &[(0, "second"), (1, "third, edited")], false),
            message_queue(&session_id, &[(1, "third, edited")], false),
        ];
        assert_eq!(client_a.take_queue_updates(), expected);
        assert_eq!(client_b.take_queue_updates(), expected);

        let error = client_a
            .request(
                REMOVE_QUEUED_MESSAGE_METHOD,
                json!({"sessionId": session_id, "id": 0}),
            )
            .await
            .expect_err("a message that's gone");
        assert_eq!(
            error.code,
            agent_client_protocol::ErrorCode::RESOURCE_NOT_FOUND
        );

        agent.send_update(&session_id, idle(acp::StopReason::EndTurn));
        let (request, _responder) = agent.next_request().await;
        assert_eq!(request.method(), "session/prompt");
        assert_eq!(
            request.params(),
            &prompt_params(&session_id, "third, edited"),
            "the agent gets the edited message"
        );
        scheduler.run();
        let emptied = vec![message_queue(&session_id, &[], false)];
        assert_eq!(client_a.take_queue_updates(), emptied);
        assert_eq!(client_b.take_queue_updates(), emptied);
    });
}

#[test]
fn stop_pauses_the_queue_for_every_client_and_the_next_send_resumes_it() {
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
        start_turn(&client_a, &agent, &session_id, "first").await;
        client_a
            .request("session/prompt", prompt_params(&session_id, "queued"))
            .await
            .expect("queued");
        scheduler.run();
        client_a.take_notifications();
        client_b.take_notifications();

        client_a.notify("session/cancel", json!({"sessionId": session_id}));
        let cancel = agent.next_notification().await;
        assert_eq!(cancel.method(), "session/cancel");
        agent.send_update(&session_id, idle(acp::StopReason::Cancelled));
        scheduler.run();
        let paused = vec![message_queue(&session_id, &[(0, "queued")], true)];
        assert_eq!(client_a.take_queue_updates(), paused);
        assert_eq!(client_b.take_queue_updates(), paused);
        assert!(
            agent.requests.is_empty(),
            "a paused queue sends nothing when the turn ends"
        );

        // The next send goes out first, and the queue follows it.
        start_turn(&client_b, &agent, &session_id, "interjection").await;
        scheduler.run();
        let resumed = vec![message_queue(&session_id, &[(0, "queued")], false)];
        assert_eq!(client_a.take_queue_updates(), resumed);
        assert_eq!(client_b.take_queue_updates(), resumed);
        agent.send_update(&session_id, idle(acp::StopReason::EndTurn));
        let (request, _responder) = agent.next_request().await;
        assert_eq!(request.params(), &prompt_params(&session_id, "queued"));
    });
}

#[test]
fn a_turn_ending_in_an_error_holds_back_the_queue_until_a_client_resumes_it() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        start_turn(&client, &agent, &session_id, "first").await;
        client
            .request("session/prompt", prompt_params(&session_id, "queued"))
            .await
            .expect("queued");
        scheduler.run();
        client.take_notifications();

        agent.send_update(
            &session_id,
            idle(acp::StopReason::Error(acp::ErrorStopReason::new())),
        );
        scheduler.run();
        assert!(agent.requests.is_empty());
        assert_eq!(
            client.take_queue_updates(),
            vec![message_queue(&session_id, &[(0, "queued")], true)]
        );

        client
            .request(
                RESUME_MESSAGE_QUEUE_METHOD,
                json!({"sessionId": session_id}),
            )
            .await
            .expect("resume the queue");
        let (request, _responder) = agent.next_request().await;
        assert_eq!(request.params(), &prompt_params(&session_id, "queued"));
    });
}

#[test]
fn a_turn_failing_for_want_of_sign_in_needs_sign_in_until_a_client_signs_in() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        start_turn(&client, &agent, &session_id, "first").await;
        client
            .request("session/prompt", prompt_params(&session_id, "queued"))
            .await
            .expect("queued");
        scheduler.run();
        client.take_notifications();

        // How claude-agent-acp's v2 sessions report an expired login: the
        // prompt was accepted (and its `user_message` stored in the session),
        // and the turn ends with this idle.
        agent.send_raw_update(
            &session_id,
            json!({
                "sessionUpdate": "state_update",
                "state": "idle",
                "stopReason": "error",
                "error": {"code": -32000, "message": "Authentication required"},
            }),
        );
        scheduler.run();
        assert!(agent.requests.is_empty());
        let notifications = client.take_notifications();
        assert!(
            notifications.contains(&thread_status(&session_id, "needs_sign_in")),
            "{notifications:?}"
        );
        assert!(
            notifications.contains(&message_queue(&session_id, &[(0, "queued")], true)),
            "the message the agent kept isn't queued again: {notifications:?}"
        );
        let threads = client
            .request("session/list", json!({}))
            .await
            .expect("list");
        assert_eq!(
            threads.pointer("/sessions/0/_meta/zed/status"),
            Some(&json!("needs_sign_in"))
        );

        client
            .request(SIGNED_IN_METHOD, json!({}))
            .await
            .expect("signed in");
        let (request, _responder) = agent.next_request().await;
        assert_eq!(request.params(), &prompt_params(&session_id, "queued"));
        scheduler.run();
        assert!(
            client
                .take_notifications()
                .contains(&thread_status(&session_id, "stopped"))
        );
    });
}

#[test]
fn a_paused_queue_and_a_message_put_back_for_sign_in_survive_a_host_restart() {
    let database = tempfile::tempdir().expect("temporary folder");
    let database = database.path().join("host.db");
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = records_tests::open_host(&database, &executor, launcher.clone()).await;
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        start_turn(&client, &agent, &session_id, "first").await;
        for text in ["second", "third"] {
            client
                .request("session/prompt", prompt_params(&session_id, text))
                .await
                .expect("queued");
        }
        agent.send_update(&session_id, idle(acp::StopReason::EndTurn));
        let (request, responder) = agent.next_request().await;
        assert_eq!(request.params(), &prompt_params(&session_id, "second"));
        responder
            .respond_with_error(Error::new(-32000, "Authentication required"))
            .expect("fail the prompt");
        scheduler.run();
        assert_eq!(
            client.take_queue_updates().last(),
            Some(&message_queue(
                &session_id,
                &[(0, "second"), (1, "third")],
                true
            )),
            "a message refused for want of sign-in goes back to the front and pauses the queue"
        );

        drop(client);
        drop(agent);
        drop(host);
        scheduler.run();

        let launcher = TestLauncher::new();
        let host = records_tests::open_host(&database, &executor, launcher.clone()).await;
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        client
            .resume(&session_id, Value::Null)
            .await
            .expect("resume");
        let notifications = client.take_notifications();
        assert!(notifications.contains(&thread_status(&session_id, "needs_sign_in")));
        assert!(notifications.contains(&message_queue(
            &session_id,
            &[(0, "second"), (1, "third")],
            true
        )));
    });
}

#[test]
fn a_queue_running_when_the_host_crashed_mid_turn_is_restored_paused() {
    let database = tempfile::tempdir().expect("temporary folder");
    let database = database.path().join("host.db");
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = records_tests::open_host(&database, &executor, launcher.clone()).await;
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        start_turn(&client, &agent, &session_id, "first").await;
        client
            .request("session/prompt", prompt_params(&session_id, "queued"))
            .await
            .expect("queued");

        drop(client);
        drop(agent);
        drop(host);
        scheduler.run();

        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = records_tests::open_host(&database, &executor, launcher.clone()).await;
        scheduler.advance_clock(AGENT_IDLE_TIMEOUT * 2);
        scheduler.run();
        assert!(
            launcher.started.lock().is_empty(),
            "a restarted Host never relaunches an agent by itself"
        );

        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        client
            .resume(&session_id, Value::Null)
            .await
            .expect("resume");
        assert_eq!(
            client.take_queue_updates(),
            vec![message_queue(&session_id, &[(0, "queued")], true)]
        );
        scheduler.run();
        assert!(launcher.started.lock().is_empty() && agent.requests.is_empty());

        client
            .request(
                RESUME_MESSAGE_QUEUE_METHOD,
                json!({"sessionId": session_id}),
            )
            .await
            .expect("resume the queue");
        let (request, responder) = agent.next_request().await;
        assert_eq!(request.method(), "session/resume");
        responder.respond(json!({})).expect("resume response");
        let (request, _responder) = agent.next_request().await;
        assert_eq!(request.params(), &prompt_params(&session_id, "queued"));
    });
}

#[test]
fn a_queue_edit_the_host_cannot_save_fails() {
    let database = tempfile::tempdir().expect("temporary folder");
    let database = database.path().join("host.db");
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = records_tests::open_host(&database, &executor, launcher.clone()).await;
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        start_turn(&client, &agent, &session_id, "first").await;
        client
            .request("session/prompt", prompt_params(&session_id, "queued"))
            .await
            .expect("queued");
        scheduler.run();

        host.0
            .records
            .break_table_for_tests("host_message_queues")
            .await;
        let error = client
            .request(
                EDIT_QUEUED_MESSAGE_METHOD,
                json!({
                    "sessionId": session_id,
                    "id": 0,
                    "content": [{"type": "text", "text": "queued, edited"}],
                }),
            )
            .await
            .expect_err("the edit isn't saved");
        assert_eq!(error.code, Error::internal_error().code);
    });
}

#[test]
fn a_queued_message_the_agent_has_not_accepted_survives_a_host_crash() {
    let database = tempfile::tempdir().expect("temporary folder");
    let database = database.path().join("host.db");
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = records_tests::open_host(&database, &executor, launcher.clone()).await;
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        start_turn(&client, &agent, &session_id, "first").await;
        client
            .request("session/prompt", prompt_params(&session_id, "queued"))
            .await
            .expect("queued");
        agent.send_update(&session_id, idle(acp::StopReason::EndTurn));
        let (request, _unanswered) = agent.next_request().await;
        assert_eq!(request.params(), &prompt_params(&session_id, "queued"));

        drop(client);
        drop(host);
        scheduler.run();
        drop(agent);
        scheduler.run();

        let launcher = TestLauncher::new();
        let host = records_tests::open_host(&database, &executor, launcher.clone()).await;
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        client
            .resume(&session_id, Value::Null)
            .await
            .expect("resume");
        assert_eq!(
            client.take_queue_updates(),
            vec![message_queue(&session_id, &[(0, "queued")], true)]
        );
    });
}

#[test]
fn messages_queued_before_a_usage_limit_go_after_the_continued_turn() {
    TestScheduler::once(async |scheduler| {
        scheduler.clock().set_utc_now(usage_limit_tests::timestamp(
            usage_limit_tests::TWO_HOURS_BEFORE_THE_RESET,
        ));
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        start_turn(&client, &agent, &session_id, "first").await;
        client
            .request("session/prompt", prompt_params(&session_id, "queued"))
            .await
            .expect("queued");
        scheduler.run();
        client.take_notifications();

        agent.send_update(&session_id, usage_limit_tests::quota_exceeded());
        scheduler.run();
        assert_eq!(
            client.take_queue_updates(),
            vec![message_queue(&session_id, &[(0, "queued")], true)],
            "the queue waits with the Thread"
        );

        scheduler.advance_clock(Duration::from_secs(2 * 60 * 60 + 90));
        scheduler.run();
        let (request, responder) = agent.next_request().await;
        assert_eq!(
            request.params()["prompt"][0]["text"],
            json!(usage_limit_tests::ZED_CONTINUE_MESSAGE)
        );
        responder
            .respond(json!({"messageId": "continue-1"}))
            .expect("prompt receipt");
        agent.send_update(&session_id, running());
        scheduler.run();
        assert_eq!(
            client.take_queue_updates(),
            vec![message_queue(&session_id, &[(0, "queued")], false)]
        );
        assert!(
            agent.requests.is_empty(),
            "the queued message goes after the continued turn"
        );

        agent.send_update(&session_id, idle(acp::StopReason::EndTurn));
        let (request, _responder) = agent.next_request().await;
        assert_eq!(request.params(), &prompt_params(&session_id, "queued"));
    });
}

#[test]
fn an_agent_exiting_mid_turn_pauses_the_queue_and_nothing_relaunches_it() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        start_turn(&client, &agent, &session_id, "first").await;
        client
            .request("session/prompt", prompt_params(&session_id, "queued"))
            .await
            .expect("queued");
        scheduler.run();
        client.take_notifications();

        let relaunched = FakeAgent::launch(&launcher, &executor).await;
        drop(agent);
        scheduler.run();
        assert_eq!(
            client.take_notifications(),
            vec![
                update_raw(
                    &session_id,
                    json!({"sessionUpdate": "state_update", "state": "idle"}),
                ),
                thread_status(&session_id, "stopped"),
                message_queue(&session_id, &[(0, "queued")], true),
            ]
        );
        scheduler.advance_clock(AGENT_IDLE_TIMEOUT * 2);
        scheduler.run();
        assert_eq!(
            launcher.started.lock().len(),
            1,
            "the Host doesn't relaunch the agent by itself"
        );

        client
            .request(
                RESUME_MESSAGE_QUEUE_METHOD,
                json!({"sessionId": session_id}),
            )
            .await
            .expect("resume the queue");
        let (request, responder) = relaunched.next_request().await;
        assert_eq!(request.method(), "session/resume");
        responder.respond(json!({})).expect("resume response");
        let (request, _responder) = relaunched.next_request().await;
        assert_eq!(request.params(), &prompt_params(&session_id, "queued"));
    });
}

pub(super) fn prompt_params(session_id: &str, text: &str) -> Value {
    json!({"sessionId": session_id, "prompt": [{"type": "text", "text": text}]})
}

/// What the Host answers a message it queues.
pub(super) fn queued_receipt(id: u64) -> Value {
    json!({
        "messageId": format!("_zed/queued/{id}"),
        "_meta": {"zed": {"queuedMessageId": id}},
    })
}

fn message_queue(session_id: &str, messages: &[(u64, &str)], paused: bool) -> (String, Value) {
    let messages = messages
        .iter()
        .map(|(id, text)| json!({"id": id, "content": [{"type": "text", "text": text}]}))
        .collect::<Vec<_>>();
    (
        "_zed/message_queue".into(),
        json!({"sessionId": session_id, "messages": messages, "paused": paused}),
    )
}

/// Sends `text` to an idle Thread and starts the turn it begins.
async fn start_turn(client: &FakeClient, agent: &FakeAgent, session_id: &str, text: &str) {
    let prompt = client.request("session/prompt", prompt_params(session_id, text));
    let (request, responder) = agent.next_request().await;
    assert_eq!(request.method(), "session/prompt");
    assert_eq!(request.params(), &prompt_params(session_id, text));
    let message_id = format!("{text}-message");
    responder
        .respond(json!({"messageId": message_id}))
        .expect("prompt receipt");
    agent.send_update(session_id, user_message(&message_id, text));
    agent.send_update(session_id, running());
    assert_eq!(
        prompt.await.expect("prompt"),
        json!({"messageId": message_id})
    );
}

impl FakeClient {
    /// The `_zed/message_queue` notifications received and not taken yet,
    /// dropping every other notification.
    fn take_queue_updates(&self) -> Vec<(String, Value)> {
        self.take_notifications()
            .into_iter()
            .filter(|(method, _)| method == "_zed/message_queue")
            .collect()
    }
}
