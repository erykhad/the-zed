use super::{
    pull_requests_tests::{TestRepository, new_session_in},
    *,
};
use std::path::{Path, PathBuf};

fn canonical(path: impl AsRef<Path>) -> PathBuf {
    std::fs::canonicalize(path).expect("canonical path")
}

#[test]
fn a_thread_created_in_a_linked_worktree_records_its_main_checkout() {
    let repository = TestRepository::new();
    let worktrees = tempfile::tempdir().expect("temporary folder");
    let worktree = worktrees.path().join("feature");
    repository.git(&[
        "worktree",
        "add",
        "--quiet",
        "-b",
        "feature",
        &worktree.to_string_lossy(),
    ]);
    let subfolder = worktree.join("crates");
    std::fs::create_dir(&subfolder).expect("create a subfolder");
    std::fs::create_dir(Path::new(&repository.root()).join("crates"))
        .expect("create the subfolder in the main checkout");
    let outside = tempfile::tempdir().expect("temporary folder");
    TestScheduler::once(async |scheduler| {
        // The Host runs `git`, whose output arrives from outside the test.
        scheduler.allow_parking();
        let executor = scheduler.background();
        let launcher = TestLauncher::new();
        let agent = FakeAgent::launch(&launcher, &executor).await;
        let host = Host::new(executor.clone(), launcher.clone());
        let client = FakeClient::attach(&host, &executor).await;
        client.initialize(AGENT_ID).await.expect("initialize");
        let worktree_folder = worktree.to_string_lossy().into_owned();
        let subfolder = subfolder.to_string_lossy().into_owned();
        let outside_folder = outside.path().to_string_lossy().into_owned();
        new_session_in(
            &client,
            &agent,
            json!({
                "cwd": worktree_folder,
                "additionalDirectories": [subfolder, outside_folder],
            }),
        )
        .await;
        scheduler.run();
        for read in host.take_main_checkout_reads() {
            read.await;
        }
        scheduler.run();

        let sessions = client
            .request("session/list", json!({}))
            .await
            .expect("session list");
        let main_checkouts = sessions["sessions"][0]["_meta"]["zed"]["mainCheckouts"]
            .as_object()
            .cloned()
            .expect("main checkouts");
        assert_eq!(main_checkouts.len(), 2, "{main_checkouts:?}");
        let main_checkout = |folder: &str| {
            canonical(
                main_checkouts[folder]
                    .as_str()
                    .expect("a main checkout path"),
            )
        };
        assert_eq!(
            main_checkout(&worktree_folder),
            canonical(repository.root())
        );
        assert_eq!(
            main_checkout(&subfolder),
            canonical(Path::new(&repository.root()).join("crates"))
        );
    });
}
