use super::*;
use std::time::Duration;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// Waits until the Host has stopped `agent`.
async fn stopped(agent: FakeAgent) {
    agent._task.await;
}

#[test]
fn host_nothing_uses_exits_after_the_idle_timeout() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let exit = host.wait_for_exit(ExitRules::default());

        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        client.new_session(&agent).await;
        scheduler.advance_clock(IDLE_TIMEOUT * 2);
        scheduler.run();
        assert!(!exit.is_ready(), "an Attached client keeps the Host up");

        drop(client);
        scheduler.run();
        scheduler.advance_clock(IDLE_TIMEOUT - Duration::from_secs(1));
        scheduler.run();
        assert!(!exit.is_ready(), "exited before the idle timeout");

        scheduler.advance_clock(Duration::from_secs(1));
        scheduler.run();
        assert_eq!(exit.await, ExitReason::Idle);
        stopped(agent).await;
    });
}

#[test]
fn running_thread_keeps_the_host_up_after_detach() {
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

        drop(client);
        scheduler.run();
        scheduler.advance_clock(IDLE_TIMEOUT * 6);
        scheduler.run();
        assert!(!exit.is_ready(), "a running Thread keeps the Host up");

        agent.send_update(&session_id, idle(acp::StopReason::EndTurn));
        scheduler.run();
        scheduler.advance_clock(IDLE_TIMEOUT - Duration::from_secs(1));
        scheduler.run();
        assert!(
            !exit.is_ready(),
            "the idle timeout starts when the turn ends"
        );

        scheduler.advance_clock(Duration::from_secs(1));
        scheduler.run();
        assert_eq!(exit.await, ExitReason::Idle);
    });
}

#[test]
fn host_nothing_attaches_to_for_30_days_exits_and_its_threads_list_as_stopped() {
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
        drop(client);
        scheduler.run();

        scheduler.advance_clock(UNATTENDED_TIMEOUT - DAY);
        scheduler.run();
        assert!(!exit.is_ready(), "exited before 30 days");

        scheduler.advance_clock(DAY);
        scheduler.run();
        assert_eq!(exit.await, ExitReason::Unattended);
        stopped(agent).await;

        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let sessions = client
            .request("session/list", json!({}))
            .await
            .expect("session list");
        assert_eq!(
            sessions["sessions"][0]["_meta"]["zed"]["status"],
            json!("stopped")
        );
    });
}

#[test]
fn attaching_restarts_the_30_days() {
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
        drop(client);
        scheduler.run();

        scheduler.advance_clock(UNATTENDED_TIMEOUT - DAY);
        scheduler.run();
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        scheduler.run();
        drop(client);
        scheduler.run();

        scheduler.advance_clock(UNATTENDED_TIMEOUT - DAY);
        scheduler.run();
        assert!(!exit.is_ready(), "Attaching restarts the 30 days");
        scheduler.advance_clock(DAY);
        scheduler.run();
        assert_eq!(exit.await, ExitReason::Unattended);
    });
}

#[test]
fn clients_get_the_host_notices() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let _agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let notice = (
            "_zed/host_notice".to_string(),
            json!({"type": "logind_kills_host"}),
        );

        let early_client = FakeClient::attach(&host, &executor).await;
        early_client.initialize(AGENT_ID).await.expect("initialize");
        scheduler.run();
        assert_eq!(early_client.take_notifications(), []);

        host.add_notice(HostNotice::LogindKillsHost);
        scheduler.run();
        assert_eq!(
            early_client.take_notifications(),
            std::slice::from_ref(&notice)
        );

        let late_client = FakeClient::attach(&host, &executor).await;
        late_client.initialize(AGENT_ID).await.expect("initialize");
        scheduler.run();
        assert_eq!(late_client.take_notifications(), [notice]);
    });
}
