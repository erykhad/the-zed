use super::*;
use chrono::{DateTime, Utc};
use claude_limits::CredentialStore;
use futures::FutureExt as _;
use http_client::{FakeHttpClient, Response};
use scheduler::Clock as _;
use std::{
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

/// Recorded from a Claude Code session that ran into the 5-hour limit: the
/// Agent SDK's error text, and the `rate_limit_info` that came with it,
/// which `claude-agent-acp` forwards as the `_claude/rateLimit` metadata
/// and the error's `rateLimit` data.
const RECORDED_LIMIT_MESSAGE: &str = "You've hit your 5-hour limit · resets 9pm (Europe/Warsaw)";
const RECORDED_RATE_LIMIT_INFO: &str = r#"{"status":"rejected","resetsAt":1796500800,"rateLimitType":"five_hour","overageStatus":"rejected","overageDisabledReason":"org_level_disabled","isUsingOverage":false}"#;
const RECORDED_RESET: &str = "2026-12-05T20:00:00Z";
/// Another recorded limit, as `claude-agent-acp` reports one that came
/// without rate limit info.
const RECORDED_INTERNAL_LIMIT_MESSAGE: &str =
    "Internal error: You've hit your limit · resets 3pm (Europe/Warsaw)";
/// A recorded failure that isn't a usage limit.
const RECORDED_OTHER_ERROR_MESSAGE: &str = "Internal error: API Error: Can't reach the API server — check your internet or DNS (ENOTFOUND)";
/// The message Zed's own auto-continue sends.
pub(super) const ZED_CONTINUE_MESSAGE: &str = "Your claude.ai usage limit has reset. Continue the task you \
    were working on when the limit was reached; do not repeat work that is already complete.";

pub(super) const TWO_HOURS_BEFORE_THE_RESET: &str = "2026-12-05T18:00:00Z";
/// Claude Code continues a little after the reset, and so do Zed and the Host.
const CONTINUE_DELAY: Duration = Duration::from_secs(90);

#[test]
fn usage_limit_continues_the_thread_at_the_reset_with_nothing_attached() {
    TestScheduler::once(async |scheduler| {
        scheduler
            .clock()
            .set_utc_now(timestamp(TWO_HOURS_BEFORE_THE_RESET));
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        start_turn(&agent, &client, &session_id).await;
        drop(client);
        scheduler.run();

        agent.send_update(&session_id, quota_exceeded());
        scheduler.run();
        assert!(host.is_waiting_for_usage_reset());

        // Well past the idle timeout, the agent stops, but the Host still
        // has the continue to send.
        scheduler.advance_clock(Duration::from_secs(15 * 60));
        scheduler.run();
        assert!(
            agent.requests.is_closed(),
            "the waiting agent keeps running"
        );
        assert!(host.is_waiting_for_usage_reset());
        let relaunched = FakeAgent::launch(&launcher, &executor).await;

        let until_continue =
            timestamp(RECORDED_RESET) + CONTINUE_DELAY - timestamp(TWO_HOURS_BEFORE_THE_RESET);
        let until_continue = until_continue.to_std().expect("positive");
        scheduler.advance_clock(until_continue - Duration::from_secs(15 * 60 + 1));
        scheduler.run();
        assert!(relaunched.requests.is_empty(), "too early to continue");

        scheduler.advance_clock(Duration::from_secs(1));
        scheduler.run();
        let (request, responder) = relaunched.next_request().await;
        assert_eq!(request.method(), "session/resume");
        assert_eq!(request.params()["sessionId"], json!(session_id));
        responder.respond(json!({})).expect("resume response");
        let (request, responder) = relaunched.next_request().await;
        assert_eq!(request.method(), "session/prompt");
        assert_eq!(
            request.params(),
            &json!({
                "sessionId": session_id,
                "prompt": [{"type": "text", "text": ZED_CONTINUE_MESSAGE}],
            })
        );
        responder
            .respond(json!({"messageId": "continue-1"}))
            .expect("prompt receipt");
        relaunched.send_update(&session_id, running());
        scheduler.run();
        assert!(!host.is_waiting_for_usage_reset());
    });
}

#[test]
fn recorded_usage_limit_errors_are_recognised_and_other_errors_are_not() {
    TestScheduler::once(async |scheduler| {
        scheduler
            .clock()
            .set_utc_now(timestamp(TWO_HOURS_BEFORE_THE_RESET));
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");

        let cases = [
            (
                quota_exceeded(),
                thread_status_waiting(Some(RECORDED_RESET)),
            ),
            (
                internal_error(RECORDED_INTERNAL_LIMIT_MESSAGE),
                // Nothing says when this one resets.
                thread_status_waiting(None),
            ),
            (
                internal_error(RECORDED_OTHER_ERROR_MESSAGE),
                json!({"status": "stopped"}),
            ),
        ];
        for (index, (error, expected_status)) in cases.into_iter().enumerate() {
            let session_id = client
                .new_session_with_id(&agent, &format!("session-{index}"))
                .await;
            agent.send_update(&session_id, running());
            agent.send_update(&session_id, error);
            scheduler.run();
            assert_eq!(
                last_status(&client.take_notifications()),
                Some(with_session(&session_id, expected_status)),
            );
        }

        scheduler.advance_clock(Duration::from_secs(24 * 60 * 60));
        scheduler.run();
        let continued = std::iter::from_fn(|| agent.requests.try_recv().ok())
            .map(|(request, _)| request.params()["sessionId"].clone())
            .collect::<Vec<_>>();
        assert_eq!(continued, vec![json!("session-0")]);
    });
}

#[test]
fn without_error_data_the_reset_time_comes_from_the_usage_update_metadata() {
    TestScheduler::once(async |scheduler| {
        scheduler
            .clock()
            .set_utc_now(timestamp(TWO_HOURS_BEFORE_THE_RESET));
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;

        agent.send_update(&session_id, running());
        agent.send_raw_update(&session_id, usage_update(recorded_rate_limit_info()));
        agent.send_update(&session_id, internal_error(RECORDED_INTERNAL_LIMIT_MESSAGE));
        scheduler.run();
        assert_eq!(
            last_status(&client.take_notifications()),
            Some(with_session(
                &session_id,
                thread_status_waiting(Some(RECORDED_RESET))
            )),
        );

        // The error's own data wins over older metadata.
        let mut later = recorded_rate_limit_info();
        later["resetsAt"] = json!(1796500800 + 60 * 60);
        agent.send_update(&session_id, running());
        agent.send_raw_update(&session_id, usage_update(later));
        agent.send_update(&session_id, quota_exceeded());
        scheduler.run();
        assert_eq!(
            last_status(&client.take_notifications()),
            Some(with_session(
                &session_id,
                thread_status_waiting(Some(RECORDED_RESET))
            )),
        );
    });
}

#[test]
fn without_metadata_the_reset_time_comes_from_the_usage_endpoint() {
    TestScheduler::once(async |scheduler| {
        scheduler
            .clock()
            .set_utc_now(timestamp(TWO_HOURS_BEFORE_THE_RESET));
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let (endpoint, requests) = usage_endpoint(
            r#"{"five_hour": {"utilization": 100.0, "resets_at": "2026-12-05T20:00:00Z"}}"#,
        );
        host.set_usage_endpoint(endpoint);
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;

        agent.send_update(&session_id, running());
        agent.send_update(&session_id, internal_error(RECORDED_INTERNAL_LIMIT_MESSAGE));
        scheduler.run();
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        assert_eq!(
            last_status(&client.take_notifications()),
            Some(with_session(
                &session_id,
                thread_status_waiting(Some(RECORDED_RESET))
            )),
        );

        let until_continue =
            timestamp(RECORDED_RESET) + CONTINUE_DELAY - timestamp(TWO_HOURS_BEFORE_THE_RESET);
        scheduler.advance_clock(until_continue.to_std().expect("positive"));
        scheduler.run();
        let (request, _) = agent.next_request().await;
        assert_eq!(request.params()["prompt"][0]["text"], ZED_CONTINUE_MESSAGE);
    });
}

#[test]
fn with_no_reset_time_anywhere_the_status_says_unknown_and_nothing_is_sent() {
    TestScheduler::once(async |scheduler| {
        scheduler
            .clock()
            .set_utc_now(timestamp(TWO_HOURS_BEFORE_THE_RESET));
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let (endpoint, requests) = usage_endpoint(
            r#"{"five_hour": {"utilization": 42.0, "resets_at": "2026-12-05T20:00:00Z"}}"#,
        );
        host.set_usage_endpoint(endpoint);
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;

        agent.send_update(&session_id, running());
        agent.send_update(&session_id, internal_error(RECORDED_INTERNAL_LIMIT_MESSAGE));
        scheduler.run();
        // The usage endpoint can take a while to report the limit.
        assert_eq!(
            last_status(&client.take_notifications()),
            Some(with_session(
                &session_id,
                json!({"status": "waiting_for_usage_reset"})
            )),
        );
        assert!(host.is_waiting_for_usage_reset());

        scheduler.advance_clock(Duration::from_secs(3 * 60));
        scheduler.run();
        assert!(requests.load(Ordering::SeqCst) > 1);
        assert_eq!(
            last_status(&client.take_notifications()),
            Some(with_session(&session_id, thread_status_waiting(None))),
        );
        assert!(!host.is_waiting_for_usage_reset());

        scheduler.advance_clock(Duration::from_secs(24 * 60 * 60));
        scheduler.run();
        assert!(agent.requests.is_empty());
    });
}

#[test]
fn session_list_and_resume_show_the_wait_and_its_time() {
    TestScheduler::once(async |scheduler| {
        scheduler
            .clock()
            .set_utc_now(timestamp(TWO_HOURS_BEFORE_THE_RESET));
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client_a = FakeClient::attach(&host, &executor).await;
        client_a.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client_a.new_session(&agent).await;
        agent.send_update(&session_id, running());
        agent.send_update(&session_id, quota_exceeded());
        scheduler.run();
        drop(client_a);

        let client_b = FakeClient::attach(&host, &executor).await;
        client_b.initialize(AGENT_ID).await.expect("initialize");
        let sessions = client_b
            .request("session/list", json!({}))
            .await
            .expect("session list");
        let status = &sessions["sessions"][0]["_meta"]["zed"];
        assert_eq!(status["status"], json!("waiting_for_usage_reset"));
        assert_eq!(status["resetsAt"], json!(RECORDED_RESET));

        client_b
            .resume(&session_id, Value::Null)
            .await
            .expect("resume");
        assert_eq!(
            last_status(&client_b.take_notifications()),
            Some(with_session(
                &session_id,
                thread_status_waiting(Some(RECORDED_RESET))
            )),
        );
    });
}

#[test]
fn stop_before_the_reset_cancels_the_auto_continue() {
    TestScheduler::once(async |scheduler| {
        scheduler
            .clock()
            .set_utc_now(timestamp(TWO_HOURS_BEFORE_THE_RESET));
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        agent.send_update(&session_id, running());
        agent.send_update(&session_id, quota_exceeded());
        scheduler.run();
        client.take_notifications();

        client.notify("session/cancel", json!({"sessionId": session_id}));
        scheduler.run();
        assert_eq!(
            client.take_notifications(),
            vec![thread_status(&session_id, "stopped")]
        );
        assert!(!host.is_waiting_for_usage_reset());

        scheduler.advance_clock(Duration::from_secs(24 * 60 * 60));
        scheduler.run();
        assert!(
            agent.requests.is_empty(),
            "nothing continues a stopped Thread"
        );
    });
}

#[test]
fn a_thread_that_a_limit_keeps_stopping_is_continued_at_most_twice() {
    TestScheduler::once(async |scheduler| {
        scheduler
            .clock()
            .set_utc_now(timestamp(TWO_HOURS_BEFORE_THE_RESET));
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;

        let hit_the_limit = || {
            agent.send_update(&session_id, running());
            agent.send_update(&session_id, quota_exceeded());
        };
        for _ in 0..2 {
            hit_the_limit();
            scheduler.advance_clock(Duration::from_secs(24 * 60 * 60));
            scheduler.run();
            let (request, responder) = agent.next_request().await;
            assert_eq!(request.params()["prompt"][0]["text"], ZED_CONTINUE_MESSAGE);
            responder
                .respond(json!({"messageId": "continue"}))
                .expect("prompt receipt");
            // Back to before the recorded reset, so that the recorded limit
            // applies again.
            let now = scheduler.clock().utc_now();
            scheduler
                .clock()
                .set_utc_now(now - chrono::TimeDelta::days(1));
        }
        hit_the_limit();
        scheduler.run();
        assert!(!host.is_waiting_for_usage_reset());

        // A prompt from a client starts the count again.
        let prompt = client.request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "Go on"}]}),
        );
        let (_, responder) = agent.next_request().await;
        responder
            .respond(json!({"messageId": "user-2"}))
            .expect("prompt receipt");
        prompt.await.expect("prompt");
        hit_the_limit();
        scheduler.run();
        assert!(host.is_waiting_for_usage_reset());
    });
}

#[test]
fn a_usage_reset_wait_keeps_the_host_up_until_it_ends() {
    TestScheduler::once(async |scheduler| {
        scheduler
            .clock()
            .set_utc_now(timestamp(TWO_HOURS_BEFORE_THE_RESET));
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let exit = host.wait_for_exit(ExitRules::default());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        start_turn(&agent, &client, &session_id).await;
        drop(client);
        agent.send_update(&session_id, quota_exceeded());
        scheduler.run();

        scheduler.advance_clock(IDLE_TIMEOUT * 6);
        scheduler.run();
        assert!(!exit.is_ready(), "the wait for the reset keeps the Host up");

        host.set_continue_after_usage_limit(false);
        scheduler.run();
        assert!(!host.is_waiting_for_usage_reset());
        scheduler.advance_clock(IDLE_TIMEOUT - Duration::from_secs(1));
        scheduler.run();
        assert!(
            !exit.is_ready(),
            "the idle timeout starts when the wait ends"
        );

        scheduler.advance_clock(Duration::from_secs(1));
        scheduler.run();
        assert_eq!(exit.await, ExitReason::Idle);
    });
}

#[test]
fn a_usage_reset_wait_holds_a_restart_when_idle_back() {
    TestScheduler::once(async |scheduler| {
        scheduler
            .clock()
            .set_utc_now(timestamp(TWO_HOURS_BEFORE_THE_RESET));
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let exit = host.wait_for_exit(ExitRules::default());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        start_turn(&agent, &client, &session_id).await;
        agent.send_update(&session_id, quota_exceeded());
        scheduler.run();

        client
            .request(RESTART_WHEN_IDLE_METHOD, json!({}))
            .await
            .expect("restart when idle");
        scheduler.advance_clock(IDLE_TIMEOUT * 6);
        scheduler.run();
        assert!(
            !exit.is_ready(),
            "the wait for the reset holds the restart back"
        );

        host.set_continue_after_usage_limit(false);
        scheduler.run();
        assert_eq!(exit.await, ExitReason::Restart);
        drop(client);
    });
}

#[test]
fn a_wait_with_no_known_reset_time_doesnt_keep_the_host_up() {
    TestScheduler::once(async |scheduler| {
        scheduler
            .clock()
            .set_utc_now(timestamp(TWO_HOURS_BEFORE_THE_RESET));
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let exit = host.wait_for_exit(ExitRules::default());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        agent.send_update(&session_id, running());
        agent.send_update(&session_id, internal_error(RECORDED_INTERNAL_LIMIT_MESSAGE));
        scheduler.run();
        assert_eq!(
            last_status(&client.take_notifications()),
            Some(with_session(&session_id, thread_status_waiting(None))),
        );
        drop(client);
        scheduler.run();

        scheduler.advance_clock(IDLE_TIMEOUT);
        scheduler.run();
        assert_eq!(exit.await, ExitReason::Idle);
    });
}

#[test]
fn with_continue_after_usage_limit_off_a_usage_limit_just_stops_the_thread() {
    TestScheduler::once(async |scheduler| {
        scheduler
            .clock()
            .set_utc_now(timestamp(TWO_HOURS_BEFORE_THE_RESET));
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        host.set_continue_after_usage_limit(false);
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let session_id = client.new_session(&agent).await;
        start_turn(&agent, &client, &session_id).await;

        agent.send_update(&session_id, quota_exceeded());
        scheduler.run();
        assert!(!host.is_waiting_for_usage_reset());
        assert_eq!(
            last_status(&client.take_notifications()),
            Some(with_session(&session_id, json!({"status": "stopped"}))),
        );

        scheduler.advance_clock(Duration::from_secs(3 * 60 * 60));
        scheduler.run();
        assert!(agent.requests.is_empty(), "nothing continues the Thread");
    });
}

async fn start_turn(agent: &FakeAgent, client: &FakeClient, session_id: &str) {
    let prompt = client.request(
        "session/prompt",
        json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "Refactor"}]}),
    );
    let (_, responder) = agent.next_request().await;
    responder
        .respond(json!({"messageId": "user-1"}))
        .expect("prompt receipt");
    agent.send_update(session_id, user_message("user-1", "Refactor"));
    agent.send_update(session_id, running());
    agent.send_update(session_id, agent_text("Working"));
    prompt.await.expect("prompt response");
}

pub(super) fn timestamp(text: &str) -> DateTime<Utc> {
    text.parse().expect("valid timestamp")
}

fn recorded_rate_limit_info() -> Value {
    serde_json::from_str(RECORDED_RATE_LIMIT_INFO).expect("valid rate limit info")
}

/// `claude-agent-acp`'s "Quota exceeded" for a limit that came with rate
/// limit info, around the recorded text and info.
pub(super) fn quota_exceeded() -> acp::SessionUpdate {
    turn_error(acp::Error::new(-32003, RECORDED_LIMIT_MESSAGE).data(json!({
        "poolId": "plan",
        "meterId": "five_hour",
        "resetsAt": "2026-12-05T20:00:00.000Z",
        "errorKind": "rate_limit",
        "rateLimit": recorded_rate_limit_info(),
    })))
}

fn internal_error(message: &str) -> acp::SessionUpdate {
    turn_error(acp::Error::new(-32603, message).data(json!({"errorKind": "rate_limit"})))
}

fn turn_error(error: acp::Error) -> acp::SessionUpdate {
    idle(acp::StopReason::Error(
        acp::ErrorStopReason::new().error(error),
    ))
}

fn usage_update(rate_limit_info: Value) -> Value {
    json!({
        "sessionUpdate": "usage_update",
        "used": 1000,
        "size": 200000,
        "_meta": {"_claude/rateLimit": rate_limit_info},
    })
}

fn thread_status_waiting(resets_at: Option<&str>) -> Value {
    match resets_at {
        Some(resets_at) => json!({"status": "waiting_for_usage_reset", "resetsAt": resets_at}),
        None => json!({"status": "waiting_for_usage_reset", "resetTimeUnknown": true}),
    }
}

fn with_session(session_id: &str, mut status: Value) -> Value {
    status["sessionId"] = json!(session_id);
    status
}

fn last_status(notifications: &[(String, Value)]) -> Option<Value> {
    notifications
        .iter()
        .rev()
        .find(|(method, _)| method == "_zed/thread_status")
        .map(|(_, params)| params.clone())
}

/// A usage endpoint that answers `response`, for an account signed in with
/// a Claude login. Also returns how many requests it got.
fn usage_endpoint(response: &'static str) -> (ClaudeUsageEndpoint, Arc<AtomicUsize>) {
    let requests = Arc::new(AtomicUsize::new(0));
    let http_client = FakeHttpClient::create({
        let requests = requests.clone();
        move |request| {
            requests.fetch_add(1, Ordering::SeqCst);
            async move {
                assert_eq!(
                    request.uri().to_string(),
                    "https://api.anthropic.com/api/oauth/usage"
                );
                Ok(Response::builder().status(200).body(response.into())?)
            }
        }
    });
    (
        ClaudeUsageEndpoint::with_credential_store(Arc::new(SignedIn), http_client),
        requests,
    )
}

struct SignedIn;

impl CredentialStore for SignedIn {
    fn read_file<'a>(&'a self, _path: &'a Path) -> BoxFuture<'a, anyhow::Result<Option<Vec<u8>>>> {
        futures::future::ready(Ok(Some(
            br#"{"claudeAiOauth": {"accessToken": "test-token"}}"#.to_vec(),
        )))
        .boxed()
    }

    fn read_keychain(&self) -> BoxFuture<'_, anyhow::Result<Option<Vec<u8>>>> {
        futures::future::ready(Ok(None)).boxed()
    }
}
