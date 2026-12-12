use std::path::{Path, PathBuf};

use agent_ui::ThreadId;
use fs::FakeFs;
use gpui::{Entity, TestAppContext};
use pretty_assertions::assert_eq;
use util::path;

use crate::linked_pull_request_tests::{
    add_pull_request, add_repository, create_thread, focus, init_thread_test, linked,
    open_project, pull_request_key, rfc3339, set_tip, time,
};
use crate::pull_request_store_tests::{add_github_repository, start_store};
use crate::test_support::FakePullRequest;
use crate::{GitHubRepository, PullRequestKey, PullRequestStore};

const PROJECT: &str = path!("/project");
const OTHER: &str = path!("/other");

async fn link_by_hand(
    store: &Entity<PullRequestStore>,
    thread_id: ThreadId,
    folder: &str,
    key: PullRequestKey,
    cx: &mut TestAppContext,
) -> Result<(), String> {
    let task = store.update(cx, |store, cx| {
        store.link_pull_request_by_hand(thread_id, PathBuf::from(folder), key, cx)
    });
    let result = task.await.map_err(|error| error.to_string());
    cx.run_until_parked();
    result
}

fn unlink(
    store: &Entity<PullRequestStore>,
    thread_id: ThreadId,
    folder: &str,
    key: PullRequestKey,
    cx: &mut TestAppContext,
) {
    store.update(cx, |store, cx| {
        store.unlink_pull_request(thread_id, Path::new(folder), &key, cx)
    });
    cx.run_until_parked();
}

#[gpui::test]
async fn test_link_set_by_hand_wins_over_discovery_and_survives_its_close(
    cx: &mut TestAppContext,
) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_pull_request(&fakes, "app", 12, "feature", "tip");
    add_pull_request(&fakes, "app", 30, "elsewhere", "their-head");
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "tip").await;
    let _project = open_project(&fs, &[PROJECT], cx).await;
    let thread = create_thread(&[PROJECT], time(0), cx);
    assert_eq!(
        linked(&store, thread, cx),
        vec!["project: octo/app#12 Open, discovered"]
    );

    link_by_hand(&store, thread, PROJECT, pull_request_key("app", 30), cx)
        .await
        .unwrap();
    assert_eq!(
        linked(&store, thread, cx),
        vec!["project: octo/app#30 Open, set by hand"]
    );

    // A newer pull request from the Thread Branch doesn't replace it.
    add_pull_request(&fakes, "app", 13, "feature", "tip");
    focus(&store, cx);
    assert_eq!(
        linked(&store, thread, cx),
        vec!["project: octo/app#30 Open, set by hand"]
    );

    // Nor does its close, even with commits the pull request lacks.
    fakes
        .github
        .finish_pull_request("github.com", "octo", "app", 30, "CLOSED", &rfc3339(5));
    set_tip(&fs, PROJECT, "newer");
    cx.run_until_parked();
    focus(&store, cx);
    assert_eq!(
        linked(&store, thread, cx),
        vec!["project: octo/app#30 Closed, set by hand, finished"]
    );

    drop(store);
    let store = start_store(&fakes, cx);
    let _project = open_project(&fs, &[PROJECT], cx).await;
    assert_eq!(
        linked(&store, thread, cx),
        vec!["project: octo/app#30 Closed, set by hand, finished"]
    );
}

#[gpui::test]
async fn test_link_by_hand_rejects_a_pull_request_github_does_not_have(
    cx: &mut TestAppContext,
) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_pull_request(&fakes, "app", 12, "feature", "tip");
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "tip").await;
    let _project = open_project(&fs, &[PROJECT], cx).await;
    let thread = create_thread(&[PROJECT], time(0), cx);

    assert_eq!(
        link_by_hand(&store, thread, PROJECT, pull_request_key("app", 404), cx).await,
        Err("GitHub has no pull request octo/app#404 that your token can see.".to_string())
    );
    assert_eq!(
        linked(&store, thread, cx),
        vec!["project: octo/app#12 Open, discovered"]
    );
}

#[gpui::test]
async fn test_unlinked_pull_request_is_never_linked_again_for_that_thread(
    cx: &mut TestAppContext,
) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_pull_request(&fakes, "app", 12, "feature", "tip");
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "tip").await;
    let _project = open_project(&fs, &[PROJECT], cx).await;
    let thread = create_thread(&[PROJECT], time(0), cx);
    assert_eq!(
        linked(&store, thread, cx),
        vec!["project: octo/app#12 Open, discovered"]
    );

    unlink(&store, thread, PROJECT, pull_request_key("app", 12), cx);
    assert_eq!(linked(&store, thread, cx), Vec::<String>::new());
    focus(&store, cx);
    assert_eq!(linked(&store, thread, cx), Vec::<String>::new());

    // Other Threads on the branch still get it.
    let other_thread = create_thread(&[PROJECT], time(1), cx);
    assert_eq!(
        linked(&store, other_thread, cx),
        vec!["project: octo/app#12 Open, discovered"]
    );

    drop(store);
    let store = start_store(&fakes, cx);
    let _project = open_project(&fs, &[PROJECT], cx).await;
    focus(&store, cx);
    assert_eq!(linked(&store, thread, cx), Vec::<String>::new());

    // A different pull request from the same branch is still discovered.
    fakes
        .github
        .finish_pull_request("github.com", "octo", "app", 12, "CLOSED", &rfc3339(5));
    add_pull_request(&fakes, "app", 13, "feature", "tip");
    focus(&store, cx);
    assert_eq!(
        linked(&store, thread, cx),
        vec!["project: octo/app#13 Open, discovered"]
    );
}

#[gpui::test]
async fn test_unlinking_a_pull_request_shown_without_a_link_hides_it(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_pull_request(&fakes, "app", 8, "feature", "tip");
    fakes
        .github
        .finish_pull_request("github.com", "octo", "app", 8, "MERGED", &rfc3339(5));
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "tip").await;
    let _project = open_project(&fs, &[PROJECT], cx).await;
    let thread = create_thread(&[PROJECT], time(0), cx);
    assert_eq!(
        linked(&store, thread, cx),
        vec!["project: octo/app#8 Merged, not linked, finished"]
    );

    unlink(&store, thread, PROJECT, pull_request_key("app", 8), cx);
    focus(&store, cx);
    assert_eq!(linked(&store, thread, cx), Vec::<String>::new());
}

#[gpui::test]
async fn test_linking_an_unlinked_pull_request_by_hand_shows_it_again(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_pull_request(&fakes, "app", 12, "feature", "tip");
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "tip").await;
    let _project = open_project(&fs, &[PROJECT], cx).await;
    let thread = create_thread(&[PROJECT], time(0), cx);
    unlink(&store, thread, PROJECT, pull_request_key("app", 12), cx);

    link_by_hand(&store, thread, PROJECT, pull_request_key("app", 12), cx)
        .await
        .unwrap();
    focus(&store, cx);
    assert_eq!(
        linked(&store, thread, cx),
        vec!["project: octo/app#12 Open, set by hand"]
    );
}

#[gpui::test]
async fn test_link_choices_list_open_pull_requests_of_each_folder(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_github_repository(&fakes, "octo", "lib");
    add_pull_request(&fakes, "app", 12, "feature", "tip");
    add_pull_request(&fakes, "app", 14, "other", "other-tip");
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest::open(9, "octo", "app", "old", "old-tip").with_state("MERGED"),
    );
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "tip").await;
    add_repository(&fs, OTHER, "lib", "feature", "tip").await;
    let _project = open_project(&fs, &[PROJECT, OTHER], cx).await;
    let thread = create_thread(&[PROJECT, OTHER], time(0), cx);

    let folders = store.read_with(cx, |store, cx| store.link_folders(thread, cx));
    assert_eq!(
        folders
            .iter()
            .map(|folder| (folder.folder.clone(), folder.repository.clone()))
            .collect::<Vec<_>>(),
        vec![
            (
                PathBuf::from(PROJECT),
                Some(GitHubRepository::new("github.com", "octo", "app"))
            ),
            (
                PathBuf::from(OTHER),
                Some(GitHubRepository::new("github.com", "octo", "lib"))
            ),
        ]
    );

    let task = store.update(cx, |store, cx| {
        store.open_pull_requests(&GitHubRepository::new("github.com", "octo", "app"), cx)
    });
    let choices = task.await.unwrap();
    assert_eq!(
        choices
            .iter()
            .map(|choice| format!(
                "{}/{}#{} {} ({})",
                choice.key.repository.owner,
                choice.key.repository.name,
                choice.key.number,
                choice.title,
                choice.head_ref_name
            ))
            .collect::<Vec<_>>(),
        vec![
            "octo/app#14 Pull request 14 (other)",
            "octo/app#12 Pull request 12 (feature)",
        ]
    );
}

#[gpui::test]
async fn test_link_and_unlink_from_either_subfolder_act_on_one_entry(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_pull_request(&fakes, "app", 12, "feature", "tip");
    add_pull_request(&fakes, "app", 30, "elsewhere", "their-head");
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "tip").await;
    let first = path!("/project/first");
    let second = path!("/project/second");
    fs.insert_tree(first, serde_json::json!({ "a.txt": "" }))
        .await;
    fs.insert_tree(second, serde_json::json!({ "b.txt": "" }))
        .await;
    let _project = open_project(&fs, &[first, second], cx).await;
    let thread = create_thread(&[first, second], time(0), cx);

    link_by_hand(&store, thread, first, pull_request_key("app", 30), cx)
        .await
        .unwrap();
    assert_eq!(
        linked(&store, thread, cx),
        vec!["project: octo/app#30 Open, set by hand"]
    );

    unlink(&store, thread, second, pull_request_key("app", 30), cx);
    assert_eq!(
        linked(&store, thread, cx),
        vec!["project: octo/app#12 Open, discovered"]
    );
    unlink(&store, thread, first, pull_request_key("app", 12), cx);
    focus(&store, cx);
    assert_eq!(linked(&store, thread, cx), Vec::<String>::new());
}
