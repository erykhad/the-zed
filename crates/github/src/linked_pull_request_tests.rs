use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use agent_ui::ThreadId;
use agent_ui::thread_metadata_store::{ThreadMetadata, ThreadMetadataStore, WorktreePaths};
use chrono::{DateTime, Utc};
use fs::FakeFs;
use gpui::{Entity, TestAppContext};
use pretty_assertions::assert_eq;
use project::{AgentId, Project};
use serde_json::json;
use util::path;
use util::path_list::PathList;

use crate::pull_request_store_tests::{
    add_github_repository, init_test, start_store, tracked_upstream,
};
use crate::test_support::{FakeGitHubDependencies, FakePullRequest};
use crate::{
    GitHubRepository, LinkSource, LinkedPullRequest, PullRequestKey, PullRequestState,
    PullRequestStore,
};

const PROJECT: &str = path!("/project");
const OTHER: &str = path!("/other");

pub(crate) fn init_thread_test(cx: &mut TestAppContext) -> FakeGitHubDependencies {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    cx.update(ThreadMetadataStore::init_global);
    cx.run_until_parked();
    fakes
}

/// Hours after the start of 2026, in UTC.
pub(crate) fn time(hours: i64) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
        + chrono::Duration::hours(hours)
}

pub(crate) fn rfc3339(hours: i64) -> String {
    time(hours).to_rfc3339()
}

fn dot_git(root: &str) -> std::path::PathBuf {
    Path::new(root).join(".git")
}

/// Adds a repository whose `origin` is `github.com/octo/<name>`, with
/// `branch` checked out at `tip`.
pub(crate) async fn add_repository(
    fs: &Arc<FakeFs>,
    root: &str,
    name: &str,
    branch: &str,
    tip: &str,
) {
    fs.insert_tree(root, json!({ ".git": {}, "file.txt": "" }))
        .await;
    fs.with_git_state(&dot_git(root), true, |state| {
        state.remotes.insert(
            "origin".into(),
            format!("https://github.com/octo/{name}.git"),
        );
    })
    .unwrap();
    checkout(fs, root, branch, tip);
}

/// Checks out `branch` at `tip`. The branch tracks `origin/<branch>`.
pub(crate) fn checkout(fs: &Arc<FakeFs>, root: &str, branch: &str, tip: &str) {
    fs.with_git_state(&dot_git(root), true, |state| {
        state.branches.insert(branch.to_string());
        state.branch_upstreams.insert(
            branch.to_string(),
            tracked_upstream(&format!("refs/remotes/origin/{branch}")),
        );
        state.current_branch_name = Some(branch.to_string());
        state.refs.insert("HEAD".into(), tip.to_string());
    })
    .unwrap();
}

pub(crate) fn set_tip(fs: &Arc<FakeFs>, root: &str, tip: &str) {
    fs.with_git_state(&dot_git(root), true, |state| {
        state.refs.insert("HEAD".into(), tip.to_string());
    })
    .unwrap();
}

fn detach_head(fs: &Arc<FakeFs>, root: &str) {
    fs.with_git_state(&dot_git(root), true, |state| {
        state.current_branch_name = None;
    })
    .unwrap();
}

pub(crate) async fn open_project(
    fs: &Arc<FakeFs>,
    roots: &[&str],
    cx: &mut TestAppContext,
) -> Entity<Project> {
    let project = Project::test(fs.clone(), roots.iter().map(|root| Path::new(*root)), cx).await;
    cx.run_until_parked();
    project
}

pub(crate) fn add_pull_request(
    fakes: &FakeGitHubDependencies,
    name: &str,
    number: u64,
    branch: &str,
    head: &str,
) {
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        name,
        FakePullRequest::open(number, "octo", name, branch, head),
    );
}

pub(crate) fn pull_request_key(name: &str, number: u64) -> PullRequestKey {
    PullRequestKey {
        repository: GitHubRepository::new("github.com", "octo", name),
        number,
    }
}

/// Creates a Thread in `folders`, as starting a Thread in the agent panel does.
pub(crate) fn create_thread(
    folders: &[&str],
    created_at: DateTime<Utc>,
    cx: &mut TestAppContext,
) -> ThreadId {
    let thread_id = ThreadId::new();
    let metadata = ThreadMetadata {
        thread_id,
        session_id: None,
        agent_id: AgentId::new("stub"),
        title: Some("Thread".into()),
        title_override: None,
        updated_at: created_at,
        created_at: Some(created_at),
        interacted_at: Some(created_at),
        worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(folders)),
        remote_connection: None,
        archived: false,
    };
    cx.update(|cx| {
        ThreadMetadataStore::global(cx).update(cx, |store, cx| store.save(metadata, cx))
    });
    cx.run_until_parked();
    thread_id
}

/// Records that the user sent a message in the Thread, as the agent panel does.
fn send_message(thread_id: ThreadId, cx: &mut TestAppContext) {
    cx.update(|cx| {
        ThreadMetadataStore::global(cx).update(cx, |store, cx| {
            let interacted_at = store
                .entry(thread_id)
                .and_then(|metadata| metadata.interacted_at)
                .unwrap_or_else(|| time(0));
            store.update_interacted_at(
                &thread_id,
                interacted_at + chrono::Duration::minutes(1),
                cx,
            );
        })
    });
    cx.run_until_parked();
}

fn archive_thread(thread_id: ThreadId, cx: &mut TestAppContext) {
    cx.update(|cx| {
        ThreadMetadataStore::global(cx).update(cx, |store, cx| store.archive(thread_id, None, cx))
    });
    cx.run_until_parked();
}

pub(crate) fn focus(store: &Entity<PullRequestStore>, cx: &mut TestAppContext) {
    cx.executor().advance_clock(Duration::from_secs(60));
    cx.update(|cx| store.update(cx, |store, cx| store.window_activated(cx)));
    cx.run_until_parked();
}

/// One line per Linked Pull Request, so expectations read like the badges.
fn describe(linked: &LinkedPullRequest) -> String {
    let folder = linked
        .folder
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut description = format!(
        "{folder}: {}/{}#{} {:?}",
        linked.pull_request.key.repository.owner,
        linked.pull_request.key.repository.name,
        linked.pull_request.key.number,
        linked.pull_request.state,
    );
    description.push_str(match linked.link_source {
        Some(LinkSource::CreatedInZed) => ", created in Zed",
        Some(LinkSource::Discovered) => ", discovered",
        Some(LinkSource::SetByHand) => ", set by hand",
        None => ", not linked",
    });
    if linked.is_finished {
        description.push_str(", finished");
    }
    description
}

pub(crate) fn linked(
    store: &Entity<PullRequestStore>,
    thread_id: ThreadId,
    cx: &mut TestAppContext,
) -> Vec<String> {
    store.read_with(cx, |store, cx| {
        store
            .linked_pull_requests(thread_id, cx)
            .iter()
            .map(describe)
            .collect()
    })
}

fn thread_branch(
    store: &Entity<PullRequestStore>,
    thread_id: ThreadId,
    folder: &str,
    cx: &mut TestAppContext,
) -> Option<String> {
    store.read_with(cx, |store, _| {
        store
            .thread_branch(thread_id, Path::new(folder))
            .map(|branch| branch.to_string())
    })
}

/// The pull request numbers read by number, in order, alone or batched.
fn pull_requests_read(fakes: &FakeGitHubDependencies) -> Vec<u64> {
    fakes
        .github
        .requests()
        .iter()
        .flat_map(|request| {
            let Some(variables) = request.variables.as_ref() else {
                return Vec::new();
            };
            match variables.get("number").and_then(|number| number.as_u64()) {
                Some(number) => vec![number],
                None => (0..)
                    .map_while(|index| variables.get(format!("number{index}"))?.as_u64())
                    .collect(),
            }
        })
        .collect()
}

#[gpui::test]
async fn test_new_thread_links_the_open_pull_request_of_its_branch(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_pull_request(&fakes, "app", 12, "feature", "tip");
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "tip").await;
    let _project = open_project(&fs, &[PROJECT], cx).await;

    let thread = create_thread(&[PROJECT], time(0), cx);
    assert_eq!(
        thread_branch(&store, thread, PROJECT, cx).as_deref(),
        Some("feature")
    );
    assert_eq!(
        linked(&store, thread, cx),
        vec!["project: octo/app#12 Open, discovered"]
    );
}

#[gpui::test]
async fn test_threads_from_before_the_store_get_no_thread_branch(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_pull_request(&fakes, "app", 12, "feature", "tip");
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "tip").await;
    let old_thread = create_thread(&[PROJECT], time(0), cx);

    let store = start_store(&fakes, cx);
    let _project = open_project(&fs, &[PROJECT], cx).await;
    send_message(old_thread, cx);

    assert_eq!(thread_branch(&store, old_thread, PROJECT, cx), None);
    assert_eq!(linked(&store, old_thread, cx), Vec::<String>::new());
}

#[gpui::test]
async fn test_old_threads_keep_their_pull_requests_when_the_checkout_switches(
    cx: &mut TestAppContext,
) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    // The last of the six branches has no pull request.
    for index in 1..=5u64 {
        add_pull_request(
            &fakes,
            "app",
            100 + index,
            &format!("feature-{index}"),
            &format!("tip-{index}"),
        );
    }
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature-1", "tip-1").await;
    let _project = open_project(&fs, &[PROJECT], cx).await;

    // Six Threads, each started while its own branch was checked out.
    let mut threads = Vec::new();
    for index in 1..=6u64 {
        let branch = format!("feature-{index}");
        let tip = format!("tip-{index}");
        checkout(&fs, PROJECT, &branch, &tip);
        cx.run_until_parked();
        threads.push(create_thread(&[PROJECT], time(index as i64), cx));
    }
    let expected = vec![
        vec!["project: octo/app#101 Open, discovered".to_string()],
        vec!["project: octo/app#102 Open, discovered".to_string()],
        vec!["project: octo/app#103 Open, discovered".to_string()],
        vec!["project: octo/app#104 Open, discovered".to_string()],
        vec!["project: octo/app#105 Open, discovered".to_string()],
        vec![],
    ];
    let all_linked = |cx: &mut TestAppContext| {
        threads
            .iter()
            .map(|thread| linked(&store, *thread, cx))
            .collect::<Vec<_>>()
    };
    assert_eq!(all_linked(cx), expected);

    add_pull_request(&fakes, "app", 107, "feature-7", "tip-7");
    checkout(&fs, PROJECT, "feature-7", "tip-7");
    cx.run_until_parked();
    focus(&store, cx);
    assert_eq!(all_linked(cx), expected);
    for (index, thread) in threads.iter().enumerate() {
        assert_eq!(
            thread_branch(&store, *thread, PROJECT, cx),
            Some(format!("feature-{}", index + 1))
        );
    }

    // Only a Thread that sends a message on the new branch takes it.
    send_message(threads[1], cx);
    assert_eq!(
        thread_branch(&store, threads[1], PROJECT, cx).as_deref(),
        Some("feature-7")
    );
    assert_eq!(
        linked(&store, threads[1], cx),
        vec!["project: octo/app#107 Open, discovered"]
    );
    let mut expected = expected;
    expected[1] = vec!["project: octo/app#107 Open, discovered".to_string()];
    assert_eq!(all_linked(cx), expected);
}

#[gpui::test]
async fn test_thread_branch_is_kept_during_a_detached_head(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_pull_request(&fakes, "app", 12, "feature", "tip");
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "tip").await;
    let _project = open_project(&fs, &[PROJECT], cx).await;
    let thread = create_thread(&[PROJECT], time(0), cx);

    // A rebase in progress also has no branch checked out.
    detach_head(&fs, PROJECT);
    cx.run_until_parked();
    send_message(thread, cx);

    assert_eq!(
        thread_branch(&store, thread, PROJECT, cx).as_deref(),
        Some("feature")
    );
    assert_eq!(
        linked(&store, thread, cx),
        vec!["project: octo/app#12 Open, discovered"]
    );
}

#[gpui::test]
async fn test_multi_folder_thread_has_a_pull_request_per_repository(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_github_repository(&fakes, "octo", "lib");
    add_pull_request(&fakes, "app", 12, "feature", "app-tip");
    add_pull_request(&fakes, "lib", 3, "feature", "lib-tip");
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "app-tip").await;
    add_repository(&fs, OTHER, "lib", "feature", "lib-tip").await;
    let _project = open_project(&fs, &[PROJECT, OTHER], cx).await;

    let thread = create_thread(&[PROJECT, OTHER], time(0), cx);
    assert_eq!(
        linked(&store, thread, cx),
        vec![
            "project: octo/app#12 Open, discovered",
            "other: octo/lib#3 Open, discovered",
        ]
    );
}

#[gpui::test]
async fn test_merged_pull_request_stays_until_new_commits_exist(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_pull_request(&fakes, "app", 4, "feature", "head");
    fakes
        .github
        .set_comparison("github.com", "octo", "app", "head", "newer", "ahead");
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "head").await;
    let _project = open_project(&fs, &[PROJECT], cx).await;
    let thread = create_thread(&[PROJECT], time(0), cx);
    assert_eq!(
        linked(&store, thread, cx),
        vec!["project: octo/app#4 Open, discovered"]
    );

    fakes
        .github
        .finish_pull_request("github.com", "octo", "app", 4, "MERGED", &rfc3339(5));
    cx.executor().advance_clock(Duration::from_secs(2 * 60));
    cx.run_until_parked();
    assert_eq!(
        linked(&store, thread, cx),
        vec!["project: octo/app#4 Merged, discovered, finished"]
    );
    assert!(pull_requests_read(&fakes).contains(&4));

    // New commits on the branch drop the link, and the search finds nothing.
    set_tip(&fs, PROJECT, "newer");
    cx.run_until_parked();
    assert_eq!(linked(&store, thread, cx), Vec::<String>::new());

    // Then a new pull request from the same branch is found and linked.
    add_pull_request(&fakes, "app", 9, "feature", "newer");
    let repository = _project.read_with(cx, |project, cx| {
        project.repositories(cx).values().next().unwrap().clone()
    });
    cx.update(|cx| store.update(cx, |store, cx| store.repository_pushed(&repository, cx)));
    cx.run_until_parked();
    assert_eq!(
        linked(&store, thread, cx),
        vec!["project: octo/app#9 Open, discovered"]
    );
}

#[gpui::test]
async fn test_links_survive_reopening_the_store(cx: &mut TestAppContext) {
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

    checkout(&fs, PROJECT, "other", "other-tip");
    cx.run_until_parked();
    drop(store);
    fakes.github.take_requests();

    let store = start_store(&fakes, cx);
    cx.run_until_parked();
    assert_eq!(
        thread_branch(&store, thread, PROJECT, cx).as_deref(),
        Some("feature")
    );
    assert_eq!(
        linked(&store, thread, cx),
        vec!["project: octo/app#12 Open, discovered"]
    );
    assert_eq!(pull_requests_read(&fakes), vec![12]);
}

#[gpui::test]
async fn test_thread_branch_change_survives_reopening_the_store(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "tip").await;
    let _project = open_project(&fs, &[PROJECT], cx).await;
    let thread = create_thread(&[PROJECT], time(0), cx);
    checkout(&fs, PROJECT, "second", "second-tip");
    cx.run_until_parked();
    send_message(thread, cx);
    drop(store);

    let store = start_store(&fakes, cx);
    cx.run_until_parked();
    assert_eq!(
        thread_branch(&store, thread, PROJECT, cx).as_deref(),
        Some("second")
    );
}

#[gpui::test]
async fn test_link_set_by_hand_is_kept_after_merge_despite_new_commits(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_pull_request(&fakes, "app", 30, "elsewhere", "their-head");
    fakes
        .github
        .finish_pull_request("github.com", "octo", "app", 30, "MERGED", &rfc3339(-5));
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "tip").await;
    let _project = open_project(&fs, &[PROJECT], cx).await;
    let thread = create_thread(&[PROJECT], time(0), cx);
    assert_eq!(linked(&store, thread, cx), Vec::<String>::new());

    cx.update(|cx| {
        store.update(cx, |store, cx| {
            store.link_pull_request(
                thread,
                Path::new(PROJECT),
                pull_request_key("app", 30),
                LinkSource::SetByHand,
                cx,
            )
        })
    });
    cx.run_until_parked();
    assert_eq!(
        linked(&store, thread, cx),
        vec!["project: octo/app#30 Merged, set by hand"]
    );

    set_tip(&fs, PROJECT, "newer");
    cx.run_until_parked();
    focus(&store, cx);
    assert_eq!(
        linked(&store, thread, cx),
        vec!["project: octo/app#30 Merged, set by hand"]
    );
}

#[gpui::test]
async fn test_closed_link_without_the_tip_is_dropped_and_searched_again(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_pull_request(&fakes, "app", 30, "feature", "old-head");
    fakes
        .github
        .finish_pull_request("github.com", "octo", "app", 30, "CLOSED", &rfc3339(5));
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "tip").await;
    let _project = open_project(&fs, &[PROJECT], cx).await;
    let thread = create_thread(&[PROJECT], time(0), cx);

    // Linked when the pull request was created from Zed, then closed, and
    // the branch has commits the pull request lacks.
    cx.update(|cx| {
        store.update(cx, |store, cx| {
            store.link_pull_request(
                thread,
                Path::new(PROJECT),
                pull_request_key("app", 30),
                LinkSource::CreatedInZed,
                cx,
            )
        })
    });
    cx.run_until_parked();
    assert_eq!(linked(&store, thread, cx), Vec::<String>::new());

    // The search follows and links an open pull request from the branch.
    add_pull_request(&fakes, "app", 31, "feature", "tip");
    focus(&store, cx);
    assert_eq!(
        linked(&store, thread, cx),
        vec!["project: octo/app#31 Open, discovered"]
    );
}

#[gpui::test]
async fn test_link_to_a_missing_pull_request_is_dropped(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "tip").await;
    let _project = open_project(&fs, &[PROJECT], cx).await;
    let thread = create_thread(&[PROJECT], time(0), cx);

    cx.update(|cx| {
        store.update(cx, |store, cx| {
            store.link_pull_request(
                thread,
                Path::new(PROJECT),
                pull_request_key("app", 404),
                LinkSource::Discovered,
                cx,
            )
        })
    });
    cx.run_until_parked();
    assert_eq!(linked(&store, thread, cx), Vec::<String>::new());

    // The dropped link isn't read again.
    fakes.github.take_requests();
    focus(&store, cx);
    assert_eq!(pull_requests_read(&fakes), Vec::<u64>::new());
}

#[gpui::test]
async fn test_search_shows_a_merged_pull_request_with_the_tip_without_linking_it(
    cx: &mut TestAppContext,
) {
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

    // With new commits on the branch, it isn't shown any more.
    set_tip(&fs, PROJECT, "newer");
    cx.run_until_parked();
    assert_eq!(linked(&store, thread, cx), Vec::<String>::new());
}

#[gpui::test]
async fn test_pull_request_is_finished_only_if_it_ended_after_the_thread_was_created(
    cx: &mut TestAppContext,
) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_pull_request(&fakes, "app", 8, "feature", "tip");
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "tip").await;
    let _project = open_project(&fs, &[PROJECT], cx).await;

    let earlier_thread = create_thread(&[PROJECT], time(0), cx);
    let later_thread = create_thread(&[PROJECT], time(10), cx);
    assert_eq!(
        linked(&store, earlier_thread, cx),
        vec!["project: octo/app#8 Open, discovered"]
    );

    fakes
        .github
        .finish_pull_request("github.com", "octo", "app", 8, "MERGED", &rfc3339(5));
    focus(&store, cx);
    assert_eq!(
        linked(&store, earlier_thread, cx),
        vec!["project: octo/app#8 Merged, discovered, finished"]
    );
    assert_eq!(
        linked(&store, later_thread, cx),
        vec!["project: octo/app#8 Merged, discovered"]
    );
    let pull_request = store.read_with(cx, |store, cx| {
        store.linked_pull_requests(earlier_thread, cx)[0]
            .pull_request
            .clone()
    });
    assert_eq!(pull_request.state, PullRequestState::Merged);
    assert_eq!(pull_request.closed_at, Some(time(5)));
}

#[gpui::test]
async fn test_no_lookup_for_a_thread_on_the_default_branch(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_pull_request(&fakes, "app", 1, "main", "tip");
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "main", "tip").await;
    let _project = open_project(&fs, &[PROJECT], cx).await;

    let thread = create_thread(&[PROJECT], time(0), cx);
    assert_eq!(
        thread_branch(&store, thread, PROJECT, cx).as_deref(),
        Some("main")
    );
    assert_eq!(linked(&store, thread, cx), Vec::<String>::new());
    assert_eq!(fakes.github.requests(), Vec::new());
}

#[gpui::test]
async fn test_archived_threads_are_never_looked_up(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_pull_request(&fakes, "app", 12, "feature", "tip");
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "tip").await;
    let _project = open_project(&fs, &[PROJECT], cx).await;
    let thread = create_thread(&[PROJECT], time(0), cx);
    checkout(&fs, PROJECT, "other", "other-tip");
    cx.run_until_parked();
    assert_eq!(
        linked(&store, thread, cx),
        vec!["project: octo/app#12 Open, discovered"]
    );

    archive_thread(thread, cx);
    assert_eq!(linked(&store, thread, cx), Vec::<String>::new());
    fakes.github.take_requests();
    cx.executor().advance_clock(Duration::from_secs(30 * 60));
    focus(&store, cx);
    let requested_heads = fakes
        .github
        .requests()
        .iter()
        .filter_map(|request| {
            Some(
                request
                    .variables
                    .as_ref()?
                    .get("head")?
                    .as_str()?
                    .to_string(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(requested_heads, vec!["other".to_string()]);
    assert_eq!(pull_requests_read(&fakes), Vec::<u64>::new());
}

#[gpui::test]
async fn test_link_is_read_by_number_when_its_repository_is_not_open(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_pull_request(&fakes, "app", 12, "feature", "tip");
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "tip").await;
    let project = open_project(&fs, &[PROJECT], cx).await;
    let thread = create_thread(&[PROJECT], time(0), cx);
    assert_eq!(
        linked(&store, thread, cx),
        vec!["project: octo/app#12 Open, discovered"]
    );

    // Closing the project, as when the Thread's workspace closes.
    drop(project);
    cx.run_until_parked();
    fakes.github.take_requests();
    focus(&store, cx);
    assert_eq!(
        linked(&store, thread, cx),
        vec!["project: octo/app#12 Open, discovered"]
    );
    assert_eq!(pull_requests_read(&fakes), vec![12]);
}

#[gpui::test]
async fn test_linked_threads_of_a_pull_request(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_pull_request(&fakes, "app", 12, "feature", "tip");
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "tip").await;
    let _project = open_project(&fs, &[PROJECT], cx).await;

    let first = create_thread(&[PROJECT], time(0), cx);
    let second = create_thread(&[PROJECT], time(1), cx);
    let archived = create_thread(&[PROJECT], time(2), cx);
    archive_thread(archived, cx);

    let linked_threads = store.read_with(cx, |store, cx| {
        store.linked_threads(&pull_request_key("app", 12), cx)
    });
    let thread_ids = linked_threads
        .iter()
        .map(|linked| linked.thread_id)
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(linked_threads.len(), 2);
    assert_eq!(thread_ids, [first, second].into_iter().collect());
    for linked in &linked_threads {
        assert_eq!(linked.title, "Thread");
        assert_eq!(linked.folder, Path::new(PROJECT));
    }
    assert_eq!(
        store.read_with(cx, |store, cx| store
            .linked_threads(&pull_request_key("app", 13), cx)),
        Vec::new()
    );
}

#[gpui::test]
async fn test_created_pull_request_is_linked_at_once(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "tip").await;
    let project = open_project(&fs, &[PROJECT], cx).await;
    let on_branch = create_thread(&[PROJECT], time(0), cx);
    checkout(&fs, PROJECT, "other", "other-tip");
    cx.run_until_parked();
    let elsewhere = create_thread(&[PROJECT], time(1), cx);
    checkout(&fs, PROJECT, "feature", "tip");
    cx.run_until_parked();

    let folders_without = |thread_id, cx: &mut TestAppContext| {
        store.read_with(cx, |store, cx| {
            store.folders_without_pull_request(thread_id, cx)
        })
    };
    assert_eq!(
        folders_without(on_branch, cx),
        vec![Path::new(PROJECT).to_path_buf()]
    );

    let repository = project.read_with(cx, |project, cx| {
        project
            .git_store()
            .read(cx)
            .repositories()
            .values()
            .next()
            .unwrap()
            .clone()
    });
    let askpass = askpass::AskPassDelegate::new(&mut cx.to_async(), |_, _, _| {});
    let task = store.update(cx, |store, cx| {
        store.create_pull_request(
            &repository,
            crate::NewPullRequest {
                target: GitHubRepository::new("github.com", "octo", "app"),
                head: "feature".into(),
                base: "main".into(),
                title: "Add the thing".into(),
                body: String::new(),
                draft: false,
            },
            askpass,
            cx,
        )
    });
    task.await.unwrap();

    assert_eq!(
        linked(&store, on_branch, cx),
        vec!["project: octo/app#1 Open, created in Zed"]
    );
    assert_eq!(linked(&store, elsewhere, cx), Vec::<String>::new());
    assert_eq!(
        folders_without(on_branch, cx),
        Vec::<std::path::PathBuf>::new()
    );

    cx.run_until_parked();
    assert_eq!(
        linked(&store, on_branch, cx),
        vec!["project: octo/app#1 Open, created in Zed"]
    );
}

#[gpui::test]
async fn test_subfolders_of_one_repository_share_one_linked_pull_request(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_pull_request(&fakes, "app", 12, "feature", "tip");
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "tip").await;
    let first = path!("/project/first");
    let second = path!("/project/second");
    fs.insert_tree(first, json!({ "a.txt": "" })).await;
    fs.insert_tree(second, json!({ "b.txt": "" })).await;
    let _project = open_project(&fs, &[first, second], cx).await;

    let thread = create_thread(&[first, second], time(0), cx);
    assert_eq!(
        linked(&store, thread, cx),
        vec!["project: octo/app#12 Open, discovered"]
    );
    assert_eq!(
        thread_branch(&store, thread, PROJECT, cx).as_deref(),
        Some("feature")
    );
    let link_folders = store.read_with(cx, |store, cx| {
        store
            .link_folders(thread, cx)
            .into_iter()
            .map(|folder| folder.folder)
            .collect::<Vec<_>>()
    });
    assert_eq!(link_folders, vec![Path::new(PROJECT).to_path_buf()]);

    // Still one after the Thread Branch moves.
    add_pull_request(&fakes, "app", 13, "second", "second-tip");
    checkout(&fs, PROJECT, "second", "second-tip");
    cx.run_until_parked();
    send_message(thread, cx);
    assert_eq!(
        linked(&store, thread, cx),
        vec!["project: octo/app#13 Open, discovered"]
    );
}

#[gpui::test]
async fn test_linked_worktrees_of_one_repository_keep_an_entry_each(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_pull_request(&fakes, "app", 12, "feature", "tip");
    add_pull_request(&fakes, "app", 13, "second", "second-tip");
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "tip").await;
    let worktree = path!("/worktrees/second");
    fs.add_linked_worktree_for_repo(
        &dot_git(PROJECT),
        true,
        git::repository::Worktree {
            path: Path::new(worktree).to_path_buf(),
            ref_name: Some("refs/heads/second".into()),
            sha: "second-tip".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;
    fs.insert_tree(worktree, json!({ "file.txt": "" })).await;
    fs.with_git_state(&dot_git(worktree), true, |state| {
        state.remotes.insert(
            "origin".into(),
            "https://github.com/octo/app.git".to_string(),
        );
    })
    .unwrap();
    checkout(&fs, worktree, "second", "second-tip");
    let _project = open_project(&fs, &[PROJECT, worktree], cx).await;

    let thread = create_thread(&[PROJECT, worktree], time(0), cx);
    let mut linked_pull_requests = linked(&store, thread, cx);
    linked_pull_requests.sort();
    assert_eq!(
        linked_pull_requests,
        vec![
            "project: octo/app#12 Open, discovered",
            "second: octo/app#13 Open, discovered",
        ]
    );
}
