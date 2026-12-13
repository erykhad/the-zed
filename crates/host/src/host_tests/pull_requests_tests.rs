use super::{
    message_queue_tests::{prompt_params, queued_receipt},
    records_tests::open_host,
    usage_limit_tests::{TWO_HOURS_BEFORE_THE_RESET, quota_exceeded, timestamp},
    *,
};
use std::{path::Path, process::Command, time::Duration};
use tempfile::TempDir;

#[test]
fn the_thread_branch_is_set_at_creation_and_replaced_only_by_a_message_sent_on_another_branch() {
    let repository = TestRepository::new();
    TestScheduler::once(async |scheduler| {
        // The Host runs `git`, whose output arrives from outside the test.
        scheduler.allow_parking();
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let subfolder = repository.path().join("crates");
        std::fs::create_dir(&subfolder).expect("create a subfolder");
        let session_id = new_session_in(
            &client,
            &agent,
            json!({
                "cwd": repository.root(),
                "additionalDirectories": [subfolder.to_string_lossy()],
            }),
        )
        .await;
        settle_branch_reads(&host, &scheduler).await;
        assert_eq!(
            thread_github(&client, &session_id).await,
            json!({
                "folders": [{"path": repository.root(), "threadBranch": "main", "unlinked": []}],
                "watches": [],
            }),
            "one repository, however many of the Thread's folders are in it"
        );

        repository.git(&["checkout", "-b", "feature"]);
        settle_branch_reads(&host, &scheduler).await;
        assert_eq!(
            thread_branch(&client, &session_id).await,
            json!("main"),
            "checking out another branch alone changes nothing"
        );

        send_message(&client, &agent, &session_id, "on feature").await;
        settle_branch_reads(&host, &scheduler).await;
        assert_eq!(thread_branch(&client, &session_id).await, json!("feature"));

        repository.git(&["checkout", "--detach"]);
        send_message(&client, &agent, &session_id, "detached").await;
        settle_branch_reads(&host, &scheduler).await;
        assert_eq!(
            thread_branch(&client, &session_id).await,
            json!("feature"),
            "a detached HEAD is no branch to replace it with"
        );
    });
}

#[test]
fn replacing_the_thread_branch_drops_a_discovered_link_but_keeps_one_set_by_hand() {
    let repository = TestRepository::new();
    TestScheduler::once(async |scheduler| {
        scheduler.allow_parking();
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = new_session_in(&client, &agent, json!({"cwd": repository.root()})).await;
        settle_branch_reads(&host, &scheduler).await;

        link(&client, &session_id, &repository, Some(1), "discovered")
            .await
            .expect("link");
        repository.git(&["checkout", "-b", "feature"]);
        send_message(&client, &agent, &session_id, "on feature").await;
        settle_branch_reads(&host, &scheduler).await;
        assert_eq!(
            thread_github(&client, &session_id).await["folders"][0],
            json!({"path": repository.root(), "threadBranch": "feature", "unlinked": []}),
        );

        link(&client, &session_id, &repository, Some(2), "set_by_hand")
            .await
            .expect("link");
        repository.git(&["checkout", "-b", "other"]);
        send_message(&client, &agent, &session_id, "on other").await;
        settle_branch_reads(&host, &scheduler).await;
        assert_eq!(
            thread_github(&client, &session_id).await["folders"][0],
            json!({
                "path": repository.root(),
                "threadBranch": "other",
                "link": {"pullRequest": pull_request(2), "source": "set_by_hand"},
                "unlinked": [],
            }),
        );
    });
}

#[test]
fn messages_the_host_sends_itself_replace_the_thread_branch() {
    let repository = TestRepository::new();
    TestScheduler::once(async |scheduler| {
        scheduler.allow_parking();
        scheduler
            .clock()
            .set_utc_now(timestamp(TWO_HOURS_BEFORE_THE_RESET));
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = new_session_in(&client, &agent, json!({"cwd": repository.root()})).await;
        start_turn(&client, &agent, &session_id, "first").await;
        settle_branch_reads(&host, &scheduler).await;
        assert_eq!(
            client
                .request("session/prompt", prompt_params(&session_id, "queued"))
                .await
                .expect("queued"),
            queued_receipt(0)
        );

        // The agent switches branches during its turn, and the queued
        // message goes out when the turn ends.
        repository.git(&["checkout", "-b", "from-queue"]);
        agent.send_update(&session_id, idle(acp::StopReason::EndTurn));
        let (request, responder) = agent.next_request().await;
        assert_eq!(request.params(), &prompt_params(&session_id, "queued"));
        responder
            .respond(json!({"messageId": "queued-message"}))
            .expect("prompt receipt");
        agent.send_update(&session_id, user_message("queued-message", "queued"));
        agent.send_update(&session_id, running());
        settle_branch_reads(&host, &scheduler).await;
        assert_eq!(
            thread_branch(&client, &session_id).await,
            json!("from-queue")
        );

        // A usage limit stops the turn, and the Host continues it at the
        // reset, after the agent stopped for being idle.
        repository.git(&["checkout", "-b", "from-continue"]);
        agent.send_update(&session_id, quota_exceeded());
        drop(client);
        scheduler.advance_clock(Duration::from_secs(15 * 60));
        scheduler.run();
        let relaunched = FakeAgent::launch(&launcher, &executor).await;
        scheduler.advance_clock(Duration::from_secs(3 * 60 * 60));
        scheduler.run();
        let (request, responder) = relaunched.next_request().await;
        assert_eq!(request.method(), "session/resume");
        responder.respond(json!({})).expect("resume response");
        let (request, responder) = relaunched.next_request().await;
        assert_eq!(request.method(), "session/prompt");
        responder
            .respond(json!({"messageId": "continue-message"}))
            .expect("prompt receipt");
        settle_branch_reads(&host, &scheduler).await;

        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        assert_eq!(
            thread_branch(&client, &session_id).await,
            json!("from-continue")
        );
    });
}

#[test]
fn linked_pull_request_and_watch_changes_from_one_client_reach_another() {
    let repository = TestRepository::new();
    TestScheduler::once(async |scheduler| {
        scheduler.allow_parking();
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client_a = FakeClient::attach(&host, &executor).await;
        client_a.initialize(AGENT_ID).await.expect("initialize");
        let client_b = FakeClient::attach(&host, &executor).await;
        client_b.initialize(AGENT_ID).await.expect("initialize");
        let session_id = new_session_in(&client_a, &agent, json!({"cwd": repository.root()})).await;
        settle_branch_reads(&host, &scheduler).await;
        client_a.take_notifications();
        client_b.take_notifications();

        let linked = link(&client_a, &session_id, &repository, Some(1), "discovered")
            .await
            .expect("link");
        let discovered_link = json!({"pullRequest": pull_request(1), "source": "discovered"});
        assert_eq!(linked["folders"][0]["link"], discovered_link);
        scheduler.run();
        assert_eq!(
            github_records(&client_b),
            vec![(session_id.clone(), linked.clone())],
            "the other client gets the link"
        );
        client_a.take_notifications();

        let watched = client_b
            .request(
                SET_WATCH_METHOD,
                json!({"sessionId": session_id, "pullRequest": pull_request(1), "watching": true}),
            )
            .await
            .expect("watch");
        assert_eq!(watched.get("movedFrom"), None);
        let watches = &watched["github"]["watches"];
        assert_eq!(watches[0]["pullRequest"], pull_request(1));
        assert_eq!(watches[0]["wakeOnFailedChecks"], json!(false));
        assert!(watches[0]["startedAt"].is_string());
        client_b
            .request(
                SET_WAKE_ON_FAILED_CHECKS_METHOD,
                json!({"sessionId": session_id, "pullRequest": pull_request(1), "wake": true}),
            )
            .await
            .expect("wake on failed checks");
        scheduler.run();
        let records = github_records(&client_a);
        assert_eq!(records.len(), 2);
        assert_eq!(
            records[1].1["watches"][0]["wakeOnFailedChecks"],
            json!(true),
            "the first client sees the Watch and its option"
        );

        // A link set by hand wins over discovery from another app.
        link(&client_b, &session_id, &repository, Some(2), "set_by_hand")
            .await
            .expect("link by hand");
        let after_discovery = link(&client_a, &session_id, &repository, Some(3), "discovered")
            .await
            .expect("discovered link");
        assert_eq!(
            after_discovery["folders"][0]["link"],
            json!({"pullRequest": pull_request(2), "source": "set_by_hand"})
        );

        let unlinked = client_a
            .request(
                UNLINK_PULL_REQUEST_METHOD,
                json!({
                    "sessionId": session_id,
                    "folder": repository.root(),
                    "pullRequest": pull_request(1),
                }),
            )
            .await
            .expect("unlink");
        assert_eq!(unlinked["folders"][0]["unlinked"], json!([pull_request(1)]));
        assert_eq!(unlinked["watches"][0]["stopReason"], json!("unlinked"));
        client_b.take_notifications();
        link(&client_b, &session_id, &repository, None, "set_by_hand")
            .await
            .expect("drop the link");
        let rediscovered = link(&client_b, &session_id, &repository, Some(1), "discovered")
            .await
            .expect("discovered link");
        assert_eq!(
            rediscovered["folders"][0].get("link"),
            None,
            "discovery never links a pull request unlinked by hand again"
        );
        scheduler.run();
        assert_eq!(
            github_records(&client_a).last().map(|(_, github)| github),
            Some(&rediscovered)
        );

        let error = link(&client_a, "nobody", &repository, Some(1), "discovered")
            .await
            .expect_err("an unknown Thread");
        assert_eq!(
            error.code,
            agent_client_protocol::ErrorCode::RESOURCE_NOT_FOUND
        );
        let error = client_a
            .request(
                SET_WATCH_METHOD,
                json!({"sessionId": session_id, "pullRequest": pull_request(7), "watching": true}),
            )
            .await
            .expect_err("a pull request the Thread doesn't link");
        assert_eq!(error.code, agent_client_protocol::ErrorCode::INVALID_PARAMS);
        assert!(agent.requests.is_empty(), "none of this involves the agent");
    });
}

#[test]
fn watching_a_pull_request_moves_the_watch_from_the_thread_that_held_it() {
    let repository = TestRepository::new();
    TestScheduler::once(async |scheduler| {
        scheduler.allow_parking();
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let cwd = json!({"cwd": repository.root()});
        let first = new_session_with(&client, &agent, cwd.clone(), "session-1").await;
        let second = new_session_with(&client, &agent, cwd, "session-2").await;
        settle_branch_reads(&host, &scheduler).await;
        for session_id in [&first, &second] {
            link(&client, session_id, &repository, Some(1), "created_in_zed")
                .await
                .expect("link");
        }
        let watch = |session_id: &str| {
            client.request(
                SET_WATCH_METHOD,
                json!({"sessionId": session_id, "pullRequest": pull_request(1), "watching": true}),
            )
        };
        watch(&first).await.expect("watch");
        client.take_notifications();

        let moved = watch(&second).await.expect("watch");
        assert_eq!(
            moved["movedFrom"],
            json!({"agent": AGENT_ID, "sessionId": first})
        );
        scheduler.run();
        let records = github_records(&client);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].0, first);
        assert_eq!(records[0].1["watches"], json!([]));
        assert_eq!(records[1].0, second);
        assert_eq!(records[1].1["watches"][0]["pullRequest"], pull_request(1));
    });
}

#[test]
fn thread_branches_links_and_watches_survive_a_host_restart() {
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
        let session_id = new_session_in(&client, &agent, json!({"cwd": repository.root()})).await;
        settle_branch_reads(&host, &scheduler).await;
        link(&client, &session_id, &repository, Some(1), "set_by_hand")
            .await
            .expect("link");
        let watched = client
            .request(
                SET_WATCH_METHOD,
                json!({"sessionId": session_id, "pullRequest": pull_request(1), "watching": true}),
            )
            .await
            .expect("watch");
        drop(client);
        drop(agent);
        drop(host);
        scheduler.run();

        let host = open_host(&database, &executor, launcher.clone()).await;
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let sessions = client
            .request("session/list", json!({}))
            .await
            .expect("session list");
        assert_eq!(
            sessions["sessions"][0]["_meta"]["zed"]["github"],
            watched["github"]
        );
        assert_eq!(
            watched["github"]["folders"][0]["threadBranch"],
            json!("main")
        );
    });
}

/// A git repository in a temporary folder, on `main` with one commit.
pub(super) struct TestRepository {
    folder: TempDir,
}

impl TestRepository {
    pub(super) fn new() -> Self {
        let repository = Self {
            folder: tempfile::tempdir().expect("temporary folder"),
        };
        repository.git(&["init", "--quiet"]);
        repository.git(&["symbolic-ref", "HEAD", "refs/heads/main"]);
        repository.git(&["commit", "--quiet", "--allow-empty", "-m", "Start"]);
        repository
    }

    fn path(&self) -> &Path {
        self.folder.path()
    }

    pub(super) fn root(&self) -> String {
        self.path().to_string_lossy().into_owned()
    }

    // The test's next step needs the repository as this leaves it.
    #[allow(clippy::disallowed_methods)]
    pub(super) fn git(&self, args: &[&str]) {
        let output = Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "")
            .env("GIT_CONFIG_SYSTEM", "")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(self.path())
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

/// Waits for the Host's reads of checked-out branches.
pub(super) async fn settle_branch_reads(host: &Host, scheduler: &TestScheduler) {
    scheduler.run();
    for read in host.take_branch_reads() {
        read.await;
    }
    scheduler.run();
}

pub(super) async fn new_session_in(
    client: &FakeClient,
    agent: &FakeAgent,
    location: Value,
) -> String {
    new_session_with(client, agent, location, "session-1").await
}

async fn new_session_with(
    client: &FakeClient,
    agent: &FakeAgent,
    mut location: Value,
    session_id: &str,
) -> String {
    location["mcpServers"] = json!([]);
    let response = client.request("session/new", location);
    let (request, responder) = agent.next_request().await;
    assert_eq!(request.method(), "session/new");
    responder
        .respond(json!({"sessionId": session_id}))
        .expect("new session response");
    response.await.expect("new session");
    session_id.to_string()
}

/// Sends a message to an idle Thread, and the agent runs a whole turn.
async fn send_message(client: &FakeClient, agent: &FakeAgent, session_id: &str, text: &str) {
    start_turn(client, agent, session_id, text).await;
    agent.send_update(session_id, idle(acp::StopReason::EndTurn));
}

/// Sends a message to an idle Thread, and the agent starts its turn.
pub(super) async fn start_turn(
    client: &FakeClient,
    agent: &FakeAgent,
    session_id: &str,
    text: &str,
) {
    let prompt = client.request("session/prompt", prompt_params(session_id, text));
    let (request, responder) = agent.next_request().await;
    assert_eq!(request.method(), "session/prompt");
    let message_id = format!("{text}-message");
    responder
        .respond(json!({"messageId": message_id}))
        .expect("prompt receipt");
    agent.send_update(session_id, user_message(&message_id, text));
    agent.send_update(session_id, running());
    prompt.await.expect("prompt");
}

async fn thread_github(client: &FakeClient, session_id: &str) -> Value {
    client
        .request(THREAD_GITHUB_METHOD, json!({"sessionId": session_id}))
        .await
        .expect("thread github")
}

async fn thread_branch(client: &FakeClient, session_id: &str) -> Value {
    thread_github(client, session_id).await["folders"][0]["threadBranch"].clone()
}

pub(super) fn link(
    client: &FakeClient,
    session_id: &str,
    repository: &TestRepository,
    number: Option<u64>,
    source: &str,
) -> Task<Result<Value, Error>> {
    client.request(
        LINK_PULL_REQUEST_METHOD,
        json!({
            "sessionId": session_id,
            "folder": repository.root(),
            "pullRequest": number.map(pull_request),
            "source": source,
        }),
    )
}

pub(super) fn pull_request(number: u64) -> Value {
    json!({"host": "github.com", "owner": "zed-industries", "name": "zed", "number": number})
}

/// The session id and `_meta.zed.github` of each `_zed/thread_record` the
/// client received and didn't take yet.
pub(super) fn github_records(client: &FakeClient) -> Vec<(String, Value)> {
    client
        .take_notifications()
        .into_iter()
        .filter(|(method, _)| method == "_zed/thread_record")
        .map(|(_, params)| {
            let session = &params["session"];
            (
                session["sessionId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                session["_meta"]["zed"]["github"].clone(),
            )
        })
        .collect()
}
