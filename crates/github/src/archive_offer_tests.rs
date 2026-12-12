use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use agent_ui::ThreadId;
use agent_ui::thread_metadata_store::ThreadMetadataStore;
use fs::FakeFs;
use git::repository::{Upstream, UpstreamTracking, UpstreamTrackingStatus};
use gpui::{Entity, TestAppContext};
use pretty_assertions::assert_eq;
use serde_json::json;
use util::path;

use crate::PullRequestStore;
use crate::linked_pull_request_tests::{create_thread, init_thread_test, open_project, time};
use crate::pull_request_store_tests::{add_github_repository, start_store};
use crate::test_support::{FakeGitHubDependencies, FakePullRequest};

const PROJECT: &str = path!("/project");
const OTHER: &str = path!("/other");

/// Adds a repository whose `origin` is `github.com/octo/<name>`, with
/// `branch` checked out at `tip`. With `ahead`, the branch tracks
/// `origin/<branch>` with that many commits not pushed; without, it has no
/// upstream.
async fn add_repository(
    fs: &Arc<FakeFs>,
    root: &str,
    name: &str,
    branch: &str,
    tip: &str,
    ahead: Option<u32>,
) {
    fs.insert_tree(root, json!({ ".git": {}, "file.txt": "" }))
        .await;
    fs.with_git_state(&Path::new(root).join(".git"), true, |state| {
        state.remotes.insert(
            "origin".into(),
            format!("https://github.com/octo/{name}.git"),
        );
        state.branches.insert(branch.to_string());
        if let Some(ahead) = ahead {
            state.branch_upstreams.insert(
                branch.to_string(),
                Upstream {
                    ref_name: format!("refs/remotes/origin/{branch}").into(),
                    tracking: UpstreamTracking::Tracked(UpstreamTrackingStatus {
                        ahead,
                        behind: 0,
                    }),
                },
            );
        }
        state.current_branch_name = Some(branch.to_string());
        state.refs.insert("HEAD".into(), tip.to_string());
    })
    .unwrap();
}

fn add_pull_request(fakes: &FakeGitHubDependencies, name: &str, number: u64, branch: &str) {
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        name,
        FakePullRequest::open(number, "octo", name, branch, &format!("{name}-tip")),
    );
}

fn finish(
    fakes: &FakeGitHubDependencies,
    name: &str,
    number: u64,
    state: &'static str,
    hours: i64,
) {
    fakes.github.finish_pull_request(
        "github.com",
        "octo",
        name,
        number,
        state,
        &time(hours).to_rfc3339(),
    );
}

fn focus(store: &Entity<PullRequestStore>, cx: &mut TestAppContext) {
    cx.executor().advance_clock(Duration::from_secs(60));
    cx.update(|cx| store.update(cx, |store, cx| store.window_activated(cx)));
    cx.run_until_parked();
}

/// The offer as the developer reads it: the finished pull requests, then
/// one line per repository it warns about.
fn offer(
    store: &Entity<PullRequestStore>,
    thread_id: ThreadId,
    cx: &mut TestAppContext,
) -> Option<Vec<String>> {
    store.read_with(cx, |store, cx| {
        let offer = store.archive_offer(thread_id, cx)?;
        let mut lines = offer
            .pull_requests
            .iter()
            .map(|key| {
                format!(
                    "{}/{}#{}",
                    key.repository.owner, key.repository.name, key.number
                )
            })
            .collect::<Vec<_>>();
        lines.extend(offer.warnings.iter().map(|warning| warning.label()));
        Some(lines)
    })
}

fn dismiss(store: &Entity<PullRequestStore>, thread_id: ThreadId, cx: &mut TestAppContext) {
    cx.update(|cx| store.update(cx, |store, cx| store.dismiss_archive_offer(thread_id, cx)));
    cx.run_until_parked();
}

#[gpui::test]
async fn test_archive_is_offered_once_the_pull_request_merges(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_pull_request(&fakes, "app", 4, "feature");
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "app-tip", Some(0)).await;
    let _project = open_project(&fs, &[PROJECT], cx).await;
    let thread = create_thread(&[PROJECT], time(0), cx);
    assert_eq!(offer(&store, thread, cx), None);

    finish(&fakes, "app", 4, "MERGED", 5);
    focus(&store, cx);
    assert_eq!(
        offer(&store, thread, cx),
        Some(vec!["octo/app#4".to_string()])
    );
}

#[gpui::test]
async fn test_closed_pull_request_also_finishes_the_thread(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_pull_request(&fakes, "app", 4, "feature");
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "app-tip", Some(0)).await;
    let _project = open_project(&fs, &[PROJECT], cx).await;
    let thread = create_thread(&[PROJECT], time(0), cx);

    finish(&fakes, "app", 4, "CLOSED", 5);
    focus(&store, cx);
    assert_eq!(
        offer(&store, thread, cx),
        Some(vec!["octo/app#4".to_string()])
    );
}

#[gpui::test]
async fn test_no_offer_for_a_pull_request_that_ended_before_the_thread(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_pull_request(&fakes, "app", 4, "feature");
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "app-tip", Some(0)).await;
    let _project = open_project(&fs, &[PROJECT], cx).await;
    let earlier_thread = create_thread(&[PROJECT], time(0), cx);
    let later_thread = create_thread(&[PROJECT], time(10), cx);

    finish(&fakes, "app", 4, "MERGED", 5);
    focus(&store, cx);
    assert_eq!(
        offer(&store, earlier_thread, cx),
        Some(vec!["octo/app#4".to_string()])
    );
    assert_eq!(offer(&store, later_thread, cx), None);
}

#[gpui::test]
async fn test_offer_waits_for_every_linked_pull_request(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_github_repository(&fakes, "octo", "lib");
    add_pull_request(&fakes, "app", 4, "feature");
    add_pull_request(&fakes, "lib", 7, "feature");
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "app-tip", Some(0)).await;
    add_repository(&fs, OTHER, "lib", "feature", "lib-tip", Some(0)).await;
    let _project = open_project(&fs, &[PROJECT, OTHER], cx).await;
    let thread = create_thread(&[PROJECT, OTHER], time(0), cx);

    finish(&fakes, "app", 4, "MERGED", 5);
    focus(&store, cx);
    assert_eq!(offer(&store, thread, cx), None);

    finish(&fakes, "lib", 7, "CLOSED", 6);
    focus(&store, cx);
    assert_eq!(
        offer(&store, thread, cx),
        Some(vec!["octo/app#4".to_string(), "octo/lib#7".to_string()])
    );
}

#[gpui::test]
async fn test_offer_names_repositories_with_unpushed_commits_or_no_pull_request(
    cx: &mut TestAppContext,
) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_github_repository(&fakes, "octo", "lib");
    add_github_repository(&fakes, "octo", "docs");
    add_pull_request(&fakes, "app", 4, "feature");
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    let docs = path!("/docs");
    add_repository(&fs, PROJECT, "app", "feature", "app-tip", Some(0)).await;
    add_repository(&fs, OTHER, "lib", "experiment", "lib-tip", Some(2)).await;
    add_repository(&fs, docs, "docs", "notes", "docs-tip", None).await;
    let _project = open_project(&fs, &[PROJECT, OTHER, docs], cx).await;
    let thread = create_thread(&[PROJECT, OTHER, docs], time(0), cx);

    finish(&fakes, "app", 4, "MERGED", 5);
    focus(&store, cx);
    assert_eq!(
        offer(&store, thread, cx),
        Some(vec![
            "octo/app#4".to_string(),
            "other: no pull request, 2 commits not pushed".to_string(),
            "docs: no pull request, commits not pushed".to_string(),
        ])
    );
}

#[gpui::test]
async fn test_declining_hides_the_offer_until_the_finished_pull_requests_change(
    cx: &mut TestAppContext,
) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_github_repository(&fakes, "octo", "lib");
    add_pull_request(&fakes, "app", 4, "feature");
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "app-tip", Some(0)).await;
    add_repository(&fs, OTHER, "lib", "feature", "lib-tip", Some(0)).await;
    let _project = open_project(&fs, &[PROJECT, OTHER], cx).await;
    let thread = create_thread(&[PROJECT, OTHER], time(0), cx);
    finish(&fakes, "app", 4, "MERGED", 5);
    focus(&store, cx);
    assert_eq!(
        offer(&store, thread, cx),
        Some(vec![
            "octo/app#4".to_string(),
            "other: no pull request".to_string(),
        ])
    );

    dismiss(&store, thread, cx);
    assert_eq!(offer(&store, thread, cx), None);
    focus(&store, cx);
    assert_eq!(offer(&store, thread, cx), None);

    // The other repository's pull request opens, then merges: a new state.
    add_pull_request(&fakes, "lib", 7, "feature");
    focus(&store, cx);
    assert_eq!(offer(&store, thread, cx), None);
    finish(&fakes, "lib", 7, "MERGED", 6);
    focus(&store, cx);
    assert_eq!(
        offer(&store, thread, cx),
        Some(vec!["octo/app#4".to_string(), "octo/lib#7".to_string()])
    );
}

#[gpui::test]
async fn test_no_offer_for_archived_threads(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_pull_request(&fakes, "app", 4, "feature");
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "app-tip", Some(0)).await;
    let _project = open_project(&fs, &[PROJECT], cx).await;
    let thread = create_thread(&[PROJECT], time(0), cx);
    finish(&fakes, "app", 4, "MERGED", 5);
    focus(&store, cx);
    assert!(offer(&store, thread, cx).is_some());

    cx.update(|cx| {
        ThreadMetadataStore::global(cx).update(cx, |store, cx| store.archive(thread, None, cx))
    });
    cx.run_until_parked();
    assert_eq!(offer(&store, thread, cx), None);
}
