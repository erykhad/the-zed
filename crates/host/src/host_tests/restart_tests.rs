use super::*;

#[test]
fn restart_when_idle_exits_once_the_last_turn_ends_even_with_a_client_attached() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let exit = host.wait_for_exit(ExitRules::default());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        agent.send_update(&session_id, running());
        scheduler.run();

        assert_eq!(
            client
                .request(RESTART_WHEN_IDLE_METHOD, json!({}))
                .await
                .expect("restart when idle"),
            json!({})
        );
        scheduler.advance_clock(IDLE_TIMEOUT * 6);
        scheduler.run();
        assert!(!exit.is_ready(), "a running Thread holds the restart back");

        agent.send_update(&session_id, agent_text("Still working"));
        scheduler.run();
        assert_eq!(
            client.next_updates(2).await,
            vec![
                update_json(&session_id, running()),
                update_json(&session_id, agent_text("Still working")),
            ],
            "the Host keeps working until it restarts"
        );

        agent.send_update(&session_id, idle(acp::StopReason::EndTurn));
        scheduler.run();
        assert_eq!(exit.await, ExitReason::Restart);
        agent._task.await;
        drop(client);
    });
}

#[test]
fn restart_when_idle_with_nothing_running_exits_at_once() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let exit = host.wait_for_exit(ExitRules::default());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        client.new_session(&agent).await;
        scheduler.run();
        assert!(!exit.is_ready(), "an Attached client keeps the Host up");

        client
            .request(RESTART_WHEN_IDLE_METHOD, json!({}))
            .await
            .expect("restart when idle");
        scheduler.run();
        assert_eq!(exit.await, ExitReason::Restart);
        drop(client);
    });
}

#[test]
fn a_prompt_waiting_for_you_holds_the_restart_back() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let exit = host.wait_for_exit(ExitRules::default());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        let permission = executor.spawn(
            agent
                .connection
                .send_request(
                    UntypedMessage::new(
                        "session/request_permission",
                        permission_params(&session_id),
                    )
                    .expect("message"),
                )
                .block_task(),
        );
        let (request, responder) = client.next_request().await;
        assert_eq!(request.method(), "session/request_permission");

        client
            .request(RESTART_WHEN_IDLE_METHOD, json!({}))
            .await
            .expect("restart when idle");
        scheduler.advance_clock(IDLE_TIMEOUT * 6);
        scheduler.run();
        assert!(
            !exit.is_ready(),
            "a prompt waiting for you holds the restart back"
        );

        responder
            .respond(json!({"outcome": {"outcome": "selected", "optionId": "allow"}}))
            .expect("answer");
        permission.await.expect("the agent gets the answer");
        scheduler.run();
        assert_eq!(exit.await, ExitReason::Restart);
        drop(client);
    });
}

#[test]
fn a_message_on_its_way_to_the_agent_holds_the_restart_back() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let exit = host.wait_for_exit(ExitRules::default());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        let prompt = client.request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "Hello"}]}),
        );
        let (request, responder) = agent.next_request().await;
        assert_eq!(request.method(), "session/prompt");

        client
            .request(RESTART_WHEN_IDLE_METHOD, json!({}))
            .await
            .expect("restart when idle");
        scheduler.run();
        assert!(
            !exit.is_ready(),
            "a message the agent hasn't taken yet holds the restart back"
        );

        agent.send_update(&session_id, running());
        responder
            .respond(json!({"messageId": "message-1"}))
            .expect("prompt receipt");
        prompt.await.expect("prompt response");
        scheduler.run();
        assert!(!exit.is_ready(), "a running Thread holds the restart back");

        agent.send_update(&session_id, idle(acp::StopReason::EndTurn));
        scheduler.run();
        assert_eq!(exit.await, ExitReason::Restart);
        drop(client);
    });
}

#[test]
fn a_turn_the_agent_accepted_holds_the_restart_back_until_it_ends() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let exit = host.wait_for_exit(ExitRules::default());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        let prompt = client.request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "Hello"}]}),
        );
        let (_, responder) = agent.next_request().await;
        responder
            .respond(json!({"messageId": "message-1"}))
            .expect("prompt receipt");
        prompt.await.expect("prompt response");

        client
            .request(RESTART_WHEN_IDLE_METHOD, json!({}))
            .await
            .expect("restart when idle");
        scheduler.run();
        assert!(
            !exit.is_ready(),
            "a turn the agent accepted but hasn't reported yet holds the restart back"
        );

        agent.send_update(&session_id, running());
        scheduler.run();
        assert!(!exit.is_ready(), "a running Thread holds the restart back");

        agent.send_update(&session_id, idle(acp::StopReason::EndTurn));
        scheduler.run();
        assert_eq!(exit.await, ExitReason::Restart);
        drop(client);
    });
}

#[test]
fn a_turn_whose_agent_exits_before_reporting_it_doesnt_hold_the_restart_back() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let exit = host.wait_for_exit(ExitRules::default());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        let prompt = client.request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "Hello"}]}),
        );
        let (_, responder) = agent.next_request().await;
        responder
            .respond(json!({"messageId": "message-1"}))
            .expect("prompt receipt");
        prompt.await.expect("prompt response");
        client
            .request(RESTART_WHEN_IDLE_METHOD, json!({}))
            .await
            .expect("restart when idle");
        scheduler.run();
        assert!(!exit.is_ready());

        drop(agent);
        scheduler.run();
        assert_eq!(exit.await, ExitReason::Restart);
        drop(client);
    });
}

#[test]
fn clients_learn_the_host_version_and_a_newer_installed_one_when_they_initialize() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let _agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let newer_installed_version = Arc::new(Mutex::new(None::<String>));
        host.set_version_source({
            let newer_installed_version = newer_installed_version.clone();
            move || HostVersion {
                version: "0.215.0".into(),
                newer_installed_version: newer_installed_version.lock().clone(),
            }
        });

        let first_client = FakeClient::attach(&host, &executor).await;
        let response = first_client.initialize(AGENT_ID).await.expect("initialize");
        assert_eq!(
            serde_json::to_value(&response).expect("serialize")["_meta"]["zed"]["host"],
            json!({"version": "0.215.0"})
        );

        *newer_installed_version.lock() = Some("0.216.0".into());
        let second_client = FakeClient::attach(&host, &executor).await;
        let response = second_client
            .initialize(AGENT_ID)
            .await
            .expect("initialize");
        assert_eq!(
            HostVersion::from_initialize_response(&response),
            Some(HostVersion {
                version: "0.215.0".into(),
                newer_installed_version: Some("0.216.0".into()),
            })
        );
        assert_eq!(
            serde_json::to_value(&response).expect("serialize")["_meta"]["zed"]["host"],
            json!({"version": "0.215.0", "newerInstalledVersion": "0.216.0"})
        );
    });
}

#[test]
fn an_older_host_reports_no_version() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let _agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        let response = client.initialize(AGENT_ID).await.expect("initialize");
        assert_eq!(HostVersion::from_initialize_response(&response), None);
    });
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
