use super::{
    message_queue_tests::{prompt_params, queued_receipt},
    pull_requests_tests::{
        TestRepository, github_records, link, new_session_in, pull_request, settle_branch_reads,
        start_turn,
    },
    records_tests::open_host,
    *,
};

#[test]
fn two_wake_ups_for_the_same_event_send_one_message_and_different_events_one_each() {
    let repository = TestRepository::new();
    TestScheduler::once(async |scheduler| {
        scheduler.allow_parking();
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let app_a = FakeClient::attach(&host, &executor).await;
        app_a.initialize(AGENT_ID).await.expect("initialize");
        let app_b = FakeClient::attach(&host, &executor).await;
        app_b.initialize(AGENT_ID).await.expect("initialize");
        let session_id = watched_thread(&host, &scheduler, &app_a, &agent, &repository).await;

        let comment = review_comment("PRRC_1");
        assert_eq!(
            wake_up(&app_a, &session_id, json!([comment]), "comment 1")
                .await
                .expect("wake up"),
            json!({"outcome": "sent"})
        );
        let (request, responder) = agent.next_request().await;
        assert_eq!(request.method(), "session/prompt");
        assert_eq!(request.params(), &prompt_params(&session_id, "comment 1"));
        responder
            .respond(json!({"messageId": "wake-1"}))
            .expect("prompt receipt");
        agent.send_update(&session_id, user_message("wake-1", "comment 1"));
        agent.send_update(&session_id, running());
        agent.send_update(&session_id, idle(acp::StopReason::EndTurn));
        scheduler.run();

        assert_eq!(
            wake_up(&app_b, &session_id, json!([comment]), "comment 1 from B")
                .await
                .expect("wake up"),
            json!({"outcome": "already_handled", "handled": [comment]}),
            "the other app polled the same comment"
        );
        let second_comment = review_comment("PRRC_2");
        assert_eq!(
            wake_up(
                &app_b,
                &session_id,
                json!([comment, second_comment]),
                "comments 1 and 2"
            )
            .await
            .expect("wake up"),
            json!({"outcome": "already_handled", "handled": [comment]}),
            "a wake-up that repeats a handled event sends nothing, so the app sends the rest alone"
        );
        scheduler.run();
        assert!(agent.requests.is_empty());

        let check = failed_check("abc123", "test");
        for (events, text) in [
            (json!([second_comment]), "comment 2"),
            (json!([check]), "check failed"),
        ] {
            assert_eq!(
                wake_up(&app_b, &session_id, events, text)
                    .await
                    .expect("wake up"),
                json!({"outcome": "sent"})
            );
            let (request, responder) = agent.next_request().await;
            assert_eq!(request.params(), &prompt_params(&session_id, text));
            responder
                .respond(json!({"messageId": format!("{text}-message")}))
                .expect("prompt receipt");
            agent.send_update(&session_id, running());
            agent.send_update(&session_id, idle(acp::StopReason::EndTurn));
            scheduler.run();
        }
        assert_eq!(
            wake_up(
                &app_a,
                &session_id,
                json!([failed_check("def456", "test")]),
                "check failed on a new commit"
            )
            .await
            .expect("wake up"),
            json!({"outcome": "sent"}),
            "the same check failing on another commit is another event"
        );
    });
}

#[test]
fn a_wake_up_during_a_busy_turn_is_queued_and_sent_after_the_turn() {
    let repository = TestRepository::new();
    TestScheduler::once(async |scheduler| {
        scheduler.allow_parking();
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = watched_thread(&host, &scheduler, &client, &agent, &repository).await;
        start_turn(&client, &agent, &session_id, "first").await;
        assert_eq!(
            wake_up(
                &client,
                &session_id,
                json!([review_comment("PRRC_1")]),
                "comment"
            )
            .await
            .expect("wake up"),
            json!({"outcome": "queued"})
        );
        assert_eq!(
            client
                .request("session/prompt", prompt_params(&session_id, "queued"))
                .await
                .expect("queued"),
            queued_receipt(1)
        );
        scheduler.run();
        assert!(agent.requests.is_empty(), "the Thread is busy");
        assert_eq!(
            client
                .take_notifications()
                .into_iter()
                .rev()
                .find(|(method, _)| method == "_zed/message_queue")
                .map(|(_, queue)| queue["messages"].clone()),
            Some(json!([
                {"id": 0, "content": [{"type": "text", "text": "comment"}]},
                {"id": 1, "content": [{"type": "text", "text": "queued"}]},
            ])),
            "the wake-up waits in the queue every client sees"
        );

        drop(client);
        for text in ["comment", "queued"] {
            agent.send_update(&session_id, idle(acp::StopReason::EndTurn));
            let (request, responder) = agent.next_request().await;
            assert_eq!(request.params(), &prompt_params(&session_id, text));
            responder
                .respond(json!({"messageId": format!("{text}-message")}))
                .expect("prompt receipt");
            agent.send_update(&session_id, running());
            scheduler.run();
        }
    });
}

#[test]
fn handled_events_survive_a_host_restart_and_a_new_one_relaunches_the_stopped_agent() {
    let repository = TestRepository::new();
    let database = tempfile::tempdir().expect("temporary folder");
    let database = database.path().join("host.db");
    TestScheduler::once(async |scheduler| {
        scheduler.allow_parking();
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = open_host(&database, &executor, launcher.clone()).await;
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = watched_thread(&host, &scheduler, &client, &agent, &repository).await;
        let comment = review_comment("PRRC_1");
        wake_up(&client, &session_id, json!([comment]), "comment 1")
            .await
            .expect("wake up");
        let (_, responder) = agent.next_request().await;
        responder
            .respond(json!({"messageId": "wake-1"}))
            .expect("prompt receipt");
        agent.send_update(&session_id, running());
        agent.send_update(&session_id, idle(acp::StopReason::EndTurn));
        scheduler.run();
        drop(client);
        drop(agent);
        drop(host);
        scheduler.run();

        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = open_host(&database, &executor, launcher.clone()).await;
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        assert_eq!(
            wake_up(&client, &session_id, json!([comment]), "comment 1 again")
                .await
                .expect("wake up"),
            json!({"outcome": "already_handled", "handled": [comment]})
        );
        scheduler.run();
        assert!(launcher.started.lock().is_empty());

        assert_eq!(
            wake_up(
                &client,
                &session_id,
                json!([review_comment("PRRC_2")]),
                "comment 2"
            )
            .await
            .expect("wake up"),
            json!({"outcome": "sent"}),
            "a Detached Thread wakes without anything Attached to it"
        );
        let (request, responder) = agent.next_request().await;
        assert_eq!(request.method(), "session/resume");
        responder.respond(json!({})).expect("resume response");
        let (request, _responder) = agent.next_request().await;
        assert_eq!(request.params(), &prompt_params(&session_id, "comment 2"));
    });
}

#[test]
fn archiving_a_thread_stops_its_watches_so_nothing_wakes_it() {
    let repository = TestRepository::new();
    TestScheduler::once(async |scheduler| {
        scheduler.allow_parking();
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let app_a = FakeClient::attach(&host, &executor).await;
        app_a.initialize(AGENT_ID).await.expect("initialize");
        let app_b = FakeClient::attach(&host, &executor).await;
        app_b.initialize(AGENT_ID).await.expect("initialize");
        let session_id = watched_thread(&host, &scheduler, &app_a, &agent, &repository).await;
        app_b.take_notifications();

        app_a
            .request(
                ARCHIVE_THREAD_METHOD,
                json!({"sessionId": session_id, "archived": true}),
            )
            .await
            .expect("archive");
        scheduler.run();
        let records = github_records(&app_b);
        assert_eq!(
            records
                .last()
                .map(|(_, github)| github["watches"][0]["stopReason"].clone()),
            Some(json!("thread_archived")),
            "every app sees the Watch stopped"
        );

        let error = wake_up(
            &app_b,
            &session_id,
            json!([review_comment("PRRC_1")]),
            "comment",
        )
        .await
        .expect_err("an archived Thread watches nothing");
        assert_eq!(error.code, agent_client_protocol::ErrorCode::INVALID_PARAMS);
        scheduler.run();
        assert!(agent.requests.is_empty());
    });
}

/// A new Thread in `repository` that links and watches pull request 1.
async fn watched_thread(
    host: &Host,
    scheduler: &TestScheduler,
    client: &FakeClient,
    agent: &FakeAgent,
    repository: &TestRepository,
) -> String {
    let session_id = new_session_in(client, agent, json!({"cwd": repository.root()})).await;
    settle_branch_reads(host, scheduler).await;
    link(client, &session_id, repository, Some(1), "set_by_hand")
        .await
        .expect("link");
    client
        .request(
            SET_WATCH_METHOD,
            json!({"sessionId": session_id, "pullRequest": pull_request(1), "watching": true}),
        )
        .await
        .expect("watch");
    scheduler.run();
    client.take_notifications();
    session_id
}

fn wake_up(
    client: &FakeClient,
    session_id: &str,
    events: Value,
    text: &str,
) -> Task<Result<Value, Error>> {
    client.request(
        WATCH_WAKE_UP_METHOD,
        json!({
            "sessionId": session_id,
            "pullRequest": pull_request(1),
            "events": events,
            "prompt": [{"type": "text", "text": text}],
        }),
    )
}

fn review_comment(id: &str) -> Value {
    json!({"type": "review_comment", "id": id})
}

fn failed_check(head_sha: &str, name: &str) -> Value {
    json!({"type": "failed_check", "headSha": head_sha, "name": name})
}
