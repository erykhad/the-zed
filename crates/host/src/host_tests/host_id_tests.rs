use super::records_tests::open_host;
use super::*;

async fn reported_host_id(host: &Host, executor: &BackgroundExecutor) -> HostId {
    let client = FakeClient::attach(host, executor).await;
    let response = client.initialize(AGENT_ID).await.expect("initialize");
    host_id_from_initialize_response(&response).expect("the Host reports its id")
}

#[test]
fn the_host_reports_the_same_id_across_restarts() {
    let folder = tempfile::tempdir().expect("temporary folder");
    let database = folder.path().join("host-stable").join("threads.db");
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let _agent = FakeAgent::launch(&launcher, &executor).await;
        let host = open_host(&database, &executor, launcher.clone()).await;
        let first_id = reported_host_id(&host, &executor).await;
        assert_eq!(
            reported_host_id(&host, &executor).await,
            first_id,
            "every client hears the same id"
        );
        drop(host);

        let restarted = open_host(&database, &executor, launcher.clone()).await;
        assert_eq!(reported_host_id(&restarted, &executor).await, first_id);
    });
}

#[test]
fn each_user_and_release_channel_has_its_own_host_id() {
    let folder = tempfile::tempdir().expect("temporary folder");
    // Each user and release channel runs its Host from its own folder.
    let stable = folder.path().join("alice/host-stable/threads.db");
    let preview = folder.path().join("alice/host-preview/threads.db");
    let other_user = folder.path().join("bob/host-stable/threads.db");
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let mut agents = Vec::new();
        for _ in 0..3 {
            agents.push(FakeAgent::launch(&launcher, &executor).await);
        }
        let mut ids = Vec::new();
        for database in [&stable, &preview, &other_user] {
            let host = open_host(database, &executor, launcher.clone()).await;
            ids.push(reported_host_id(&host, &executor).await);
        }
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 3, "{ids:?}");
    });
}

#[test]
fn a_thread_list_client_hears_the_host_id_its_notices_and_can_restart_it() {
    TestScheduler::once(async |scheduler| {
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let exit = host.wait_for_exit(ExitRules::default());
        let id = reported_host_id(&host, &executor).await;
        let logind_notice = (
            "_zed/host_notice".to_string(),
            json!({"type": "logind_kills_host"}),
        );

        let list = FakeClient::attach(&host, &executor).await;
        let response = list
            .initialize_thread_list()
            .await
            .expect("initialize a Thread list");
        assert_eq!(host_id_from_initialize_response(&response), Some(id));
        host.add_notice(HostNotice::LogindKillsHost);
        scheduler.run();
        assert_eq!(list.take_notifications(), vec![logind_notice.clone()]);

        let later_list = FakeClient::attach(&host, &executor).await;
        later_list
            .initialize_thread_list()
            .await
            .expect("initialize a Thread list");
        scheduler.run();
        assert_eq!(
            later_list.take_notifications(),
            vec![logind_notice],
            "a Thread list hears the notices after it initializes"
        );

        assert_eq!(
            list.request(RESTART_WHEN_IDLE_METHOD, json!({}))
                .await
                .expect("restart when idle"),
            json!({})
        );
        scheduler.run();
        assert_eq!(exit.await, ExitReason::Restart);
        drop(agent);
    });
}
