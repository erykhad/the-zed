use super::*;

const OTHER_AGENT_ID: &str = "codex-acp";

impl FakeClient {
    /// Attaches as a Zed app's sidebar does: to no agent, following every
    /// Thread on the Host.
    pub(super) async fn initialize_thread_list(&self) -> Result<acp::InitializeResponse, Error> {
        let mut meta = acp::Meta::new();
        meta.insert("zed".into(), json!({"threadList": true}));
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

    /// The `_zed/thread_record`s received and not taken yet, as listed
    /// Threads.
    fn take_listed_threads(&self) -> Vec<ListedThread> {
        self.take_notifications()
            .into_iter()
            .map(|(method, params)| {
                assert_eq!(method, "_zed/thread_record", "{params}");
                ListedThread::from_value(params["session"].clone()).expect("listed Thread")
            })
            .collect()
    }
}

fn listed(session_id: &str, agent: &str, status: &str) -> Value {
    json!({
        "sessionId": session_id,
        "cwd": "/project",
        "updatedAt": TEST_START_TIME,
        "archived": false,
        "_meta": {"zed": {"status": status, "createdAt": TEST_START_TIME, "agent": agent}},
    })
}

fn statuses(threads: &[ListedThread]) -> Vec<(String, HostThreadStatus)> {
    threads
        .iter()
        .map(|thread| (thread.session_id.to_string(), thread.meta.zed.status))
        .collect()
}

#[test]
fn thread_list_shows_every_agents_threads_and_statuses_without_a_replay() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let other_agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let working = client.new_session_with_id(&agent, "working").await;
        agent.send_update(&working, running());
        let other_client = FakeClient::attach(&host, &executor).await;
        other_client
            .initialize(OTHER_AGENT_ID)
            .await
            .expect("initialize");
        other_client
            .new_session_with_id(&other_agent, "elsewhere")
            .await;
        scheduler.run();

        let list = FakeClient::attach(&host, &executor).await;
        list.initialize_thread_list()
            .await
            .expect("initialize a Thread list");
        let sessions = list
            .request("session/list", json!({}))
            .await
            .expect("session list");
        assert_eq!(
            sessions,
            json!({"sessions": [
                listed("working", AGENT_ID, "running"),
                listed("elsewhere", OTHER_AGENT_ID, "stopped"),
            ]})
        );
        scheduler.run();
        assert_eq!(list.take_notifications(), vec![]);
        assert!(agent.requests.is_empty() && other_agent.requests.is_empty());
    });
}

#[test]
fn thread_list_hears_about_new_threads_and_their_changes() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let list = FakeClient::attach(&host, &executor).await;
        list.initialize_thread_list()
            .await
            .expect("initialize a Thread list");
        list.request("session/list", json!({}))
            .await
            .expect("session list");

        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        scheduler.run();
        assert_eq!(
            statuses(&list.take_listed_threads()),
            [(session_id.clone(), HostThreadStatus::Stopped)]
        );

        agent.send_update(&session_id, user_message("user-1", "Hello"));
        agent.send_update(&session_id, running());
        agent.send_update(&session_id, agent_text("Hi"));
        agent.send_update(&session_id, agent_text(" there"));
        scheduler.run();
        assert_eq!(
            statuses(&list.take_listed_threads()),
            [(session_id.clone(), HostThreadStatus::Running)],
            "streamed text alone isn't news"
        );

        agent.send_raw_update(
            &session_id,
            json!({"sessionUpdate": "session_info_update", "title": "Greeting"}),
        );
        scheduler.run();
        let threads = list.take_listed_threads();
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].title.as_deref(), Some("Greeting"));

        agent.send_update(&session_id, idle(acp::StopReason::EndTurn));
        scheduler.run();
        assert_eq!(
            statuses(&list.take_listed_threads()),
            [(session_id.clone(), HostThreadStatus::Stopped)]
        );

        client
            .request(
                RENAME_THREAD_METHOD,
                json!({"sessionId": session_id, "title": "Renamed"}),
            )
            .await
            .expect("rename");
        scheduler.run();
        let threads = list.take_listed_threads();
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].title.as_deref(), Some("Renamed"));
    });
}

#[test]
fn other_clients_of_the_agent_hear_about_a_new_thread() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let creator = FakeClient::attach(&host, &executor).await;
        creator.initialize(AGENT_ID).await.expect("initialize");
        let other = FakeClient::attach(&host, &executor).await;
        other.initialize(AGENT_ID).await.expect("initialize");

        let session_id = creator.new_session(&agent).await;
        scheduler.run();
        assert_eq!(creator.take_notifications(), vec![]);
        let notifications = other.take_notifications();
        assert_eq!(notifications.len(), 1);
        let (method, params) = &notifications[0];
        assert_eq!(method, "_zed/thread_record");
        assert_eq!(params["session"]["sessionId"], json!(session_id));
        assert_eq!(
            params["session"]["_meta"]["zed"]["status"],
            json!("stopped")
        );
    });
}

#[test]
fn thread_list_renames_and_archives_threads_of_the_agent_it_names() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        let list = FakeClient::attach(&host, &executor).await;
        list.initialize_thread_list()
            .await
            .expect("initialize a Thread list");
        list.request("session/list", json!({}))
            .await
            .expect("session list");

        let unnamed = list
            .request(
                RENAME_THREAD_METHOD,
                json!({"sessionId": session_id, "title": "Renamed"}),
            )
            .await;
        assert!(unnamed.is_err(), "a rename must name the agent");
        let unknown = list
            .request(
                ARCHIVE_THREAD_METHOD,
                json!({"agent": OTHER_AGENT_ID, "sessionId": session_id, "archived": true}),
            )
            .await;
        assert!(unknown.is_err(), "no such Thread for that agent");

        list.request(
            RENAME_THREAD_METHOD,
            json!({"agent": AGENT_ID, "sessionId": session_id, "title": "Renamed"}),
        )
        .await
        .expect("rename");
        list.request(
            ARCHIVE_THREAD_METHOD,
            json!({"agent": AGENT_ID, "sessionId": session_id, "archived": true}),
        )
        .await
        .expect("archive");
        scheduler.run();
        let threads = list.take_listed_threads();
        let last = threads.last().expect("changes were sent");
        assert_eq!(last.title.as_deref(), Some("Renamed"));
        assert!(last.archived);

        let sessions = client
            .request("session/list", json!({}))
            .await
            .expect("session list");
        assert_eq!(sessions["sessions"][0]["title"], json!("Renamed"));
        assert_eq!(sessions["sessions"][0]["archived"], json!(true));
    });
}

#[test]
fn an_open_thread_list_keeps_the_host_up() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let host = Host::new(executor.clone(), launcher.clone());
        let exit = host.wait_for_exit(ExitRules::default());
        let list = FakeClient::attach(&host, &executor).await;
        list.initialize_thread_list()
            .await
            .expect("initialize a Thread list");
        scheduler.advance_clock(IDLE_TIMEOUT * 2);
        scheduler.run();
        assert!(!exit.is_ready(), "a Zed window on the remote keeps it up");

        drop(list);
        scheduler.run();
        scheduler.advance_clock(IDLE_TIMEOUT);
        scheduler.run();
        assert_eq!(exit.await, ExitReason::Idle);
    });
}

#[test]
fn a_client_can_list_the_agents_own_sessions() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");

        let sessions = client.request(
            "session/list",
            json!({"_meta": {"zed": {"agentSessions": true}}}),
        );
        let (request, responder) = agent.next_request().await;
        assert_eq!(request.method(), "session/list");
        let older = json!({"sessions": [{"sessionId": "from-before-the-host", "cwd": "/project"}]});
        responder.respond(older.clone()).expect("answer");
        assert_eq!(sessions.await.expect("session list"), older);
        scheduler.run();
    });
}

#[test]
fn deleting_a_thread_removes_it_for_every_client() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let other = FakeClient::attach(&host, &executor).await;
        other.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        let list = FakeClient::attach(&host, &executor).await;
        list.initialize_thread_list()
            .await
            .expect("initialize a Thread list");
        list.request("session/list", json!({}))
            .await
            .expect("session list");
        agent.send_update(&session_id, user_message("user-1", "Hello"));
        agent.send_update(&session_id, running());
        scheduler.run();
        other.take_notifications();
        list.take_notifications();

        let refused = client
            .request("session/delete", json!({"sessionId": session_id}))
            .await;
        assert!(refused.is_err(), "a running Thread isn't deleted");

        agent.send_update(&session_id, idle(acp::StopReason::EndTurn));
        scheduler.run();
        list.take_notifications();
        client
            .request("session/delete", json!({"sessionId": session_id}))
            .await
            .expect("delete");
        scheduler.run();
        assert!(
            agent.requests.is_empty(),
            "an agent that can't delete sessions isn't asked to"
        );
        assert_eq!(
            other.take_notifications(),
            vec![(
                "_zed/thread_removed".to_string(),
                json!({"sessionId": session_id}),
            )]
        );
        assert_eq!(
            list.take_notifications(),
            vec![(
                "_zed/thread_removed".to_string(),
                json!({"sessionId": session_id, "agent": AGENT_ID}),
            )]
        );
        let sessions = list
            .request("session/list", json!({}))
            .await
            .expect("session list");
        assert_eq!(sessions, json!({"sessions": []}));
    });
}

#[test]
fn thread_list_comes_in_pages() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        host.set_thread_list_page_size(2);
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        for session_id in ["first", "second", "third"] {
            client.new_session_with_id(&agent, session_id).await;
        }
        let list = FakeClient::attach(&host, &executor).await;
        list.initialize_thread_list()
            .await
            .expect("initialize a Thread list");

        let first_page = list
            .request("session/list", json!({}))
            .await
            .expect("first page");
        let sessions = |page: &Value| {
            page["sessions"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|session| session["sessionId"].clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(sessions(&first_page), [json!("first"), json!("second")]);
        let cursor = first_page["nextCursor"].clone();
        assert!(cursor.is_string(), "{first_page}");

        let last_page = list
            .request("session/list", json!({"cursor": cursor}))
            .await
            .expect("last page");
        assert_eq!(sessions(&last_page), [json!("third")]);
        assert_eq!(last_page.get("nextCursor"), None);
    });
}
