use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use acp_thread::{AcpThread, AgentConnection as _, StubAgentConnection};
use agent_client_protocol::v1::schema as acp;
use agent_ui::ThreadId;
use agent_ui::thread_metadata_store::{ThreadMetadata, ThreadMetadataStore, WorktreePaths};
use chrono::{DateTime, Utc};
use fs::FakeFs;
use git::repository::{Upstream, UpstreamTracking, UpstreamTrackingStatus};
use gpui::{AppContext as _, Entity, TestAppContext, WindowId};
use pretty_assertions::assert_eq;
use project::{AgentId, Project};
use project::git_store::Repository;
use serde_json::{Value, json};
use util::path;
use util::path_list::PathList;

use crate::PullRequestStore;
use crate::linked_pull_request_tests::{
    create_thread, focus, init_thread_test, linked, open_project, pull_request_key,
};
use crate::pull_request_store_tests::{add_github_repository, describe, start_store};
use crate::test_support::{FakeGitHubDependencies, FakePullRequest, FakeRequest};

const PROJECT: &str = path!("/project");
const OTHER: &str = path!("/other");

fn dot_git(root: &str) -> std::path::PathBuf {
    Path::new(root).join(".git")
}

/// Checks out `branch` at `tip`. With `ahead`, it tracks `origin/<branch>`
/// with that many commits not pushed; without, it has no upstream.
fn set_branch(fs: &Arc<FakeFs>, root: &str, branch: &str, tip: &str, ahead: Option<u32>) {
    fs.with_git_state(&dot_git(root), true, |state| {
        state.branches.insert(branch.to_string());
        match ahead {
            Some(ahead) => {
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
            None => {
                state.branch_upstreams.remove(branch);
            }
        }
        state.current_branch_name = Some(branch.to_string());
        state.refs.insert("HEAD".into(), tip.to_string());
    })
    .unwrap();
}

/// Adds a repository whose `origin` is `github.com/octo/<name>`.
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
    fs.with_git_state(&dot_git(root), true, |state| {
        state.remotes.insert(
            "origin".into(),
            format!("https://github.com/octo/{name}.git"),
        );
    })
    .unwrap();
    set_branch(fs, root, branch, tip, ahead);
}

fn repository(project: &Entity<Project>, root: &str, cx: &mut TestAppContext) -> Entity<Repository> {
    project.read_with(cx, |project, cx| {
        project
            .repositories(cx)
            .values()
            .find(|repository| {
                repository.read(cx).work_directory_abs_path.as_ref() == Path::new(root)
            })
            .expect("the repository should be open")
            .clone()
    })
}

fn status(
    store: &Entity<PullRequestStore>,
    repository: &Entity<Repository>,
    cx: &mut TestAppContext,
) -> String {
    store.read_with(cx, |store, _| describe(&store.branch_pull_request(repository)))
}

fn advance(seconds: u64, cx: &mut TestAppContext) {
    cx.executor().advance_clock(Duration::from_secs(seconds));
    cx.run_until_parked();
}

/// Each branch search a request sent, as `<repository>:<branch>`, whether
/// searched alone or batched with others.
fn searches(requests: &[FakeRequest]) -> Vec<String> {
    let mut searches = Vec::new();
    for request in requests {
        let Some(Value::Object(variables)) = &request.variables else {
            continue;
        };
        let variable = |name: &str| variables.get(name).and_then(Value::as_str);
        if let (Some(name), Some(head)) = (variable("name"), variable("head")) {
            searches.push(format!("{name}:{head}"));
        }
        let mut index = 0;
        while let (Some(name), Some(head)) = (
            variable(&format!("name{index}")),
            variable(&format!("head{index}")),
        ) {
            searches.push(format!("{name}:{head}"));
            index += 1;
        }
    }
    searches
}

fn take_searches(fakes: &FakeGitHubDependencies) -> Vec<String> {
    searches(&fakes.github.take_requests())
}

#[gpui::test]
async fn test_startup_with_in_sync_branches_sends_no_push_lookups(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    let _store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "tip", Some(0)).await;
    let _project = open_project(&fs, &[PROJECT], cx).await;

    assert_eq!(take_searches(&fakes), vec!["app:feature"]);
    advance(15 * 60, cx);
    assert_eq!(take_searches(&fakes), Vec::<String>::new());
}

#[gpui::test]
async fn test_push_then_gh_pr_create_shows_the_pull_request_within_seconds(
    cx: &mut TestAppContext,
) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "tip", None).await;
    let project = open_project(&fs, &[PROJECT], cx).await;
    let repository = repository(&project, PROJECT, cx);
    assert_eq!(status(&store, &repository, cx), "no pull request");
    assert_eq!(take_searches(&fakes), vec!["app:feature"]);

    // The agent runs `git push -u origin feature`, then `gh pr create`.
    set_branch(&fs, PROJECT, "feature", "tip", Some(0));
    cx.run_until_parked();
    assert_eq!(take_searches(&fakes), vec!["app:feature"]);
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest::open(12, "octo", "app", "feature", "tip"),
    );

    advance(10, cx);
    assert_eq!(take_searches(&fakes), vec!["app:feature"]);
    assert_eq!(
        status(&store, &repository, cx),
        "octo/app#12 Open, Mergeable"
    );

    // The follow-ups at 30 seconds and 2 minutes stop once the pull request
    // is open, and the open pull request's own timer takes over.
    advance(20, cx);
    advance(90, cx);
    assert_eq!(take_searches(&fakes), Vec::<String>::new());
    advance(10, cx);
    assert_eq!(take_searches(&fakes), vec!["app:feature"]);
}

#[gpui::test]
async fn test_commit_and_push_between_scans_is_a_push(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    let _store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "first", Some(0)).await;
    let _project = open_project(&fs, &[PROJECT], cx).await;
    fakes.github.take_requests();

    set_branch(&fs, PROJECT, "feature", "second", Some(0));
    cx.run_until_parked();
    assert_eq!(take_searches(&fakes), vec!["app:feature"]);
}

#[gpui::test]
async fn test_force_push_after_a_rebase_is_a_push(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    let _store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "before-rebase", Some(0)).await;
    let _project = open_project(&fs, &[PROJECT], cx).await;
    fakes.github.take_requests();

    // The rebase leaves the branch diverged from its upstream until the force-push.
    set_branch(&fs, PROJECT, "feature", "rebased", Some(3));
    cx.run_until_parked();
    assert_eq!(take_searches(&fakes), Vec::<String>::new());

    set_branch(&fs, PROJECT, "feature", "rebased", Some(0));
    cx.run_until_parked();
    assert_eq!(take_searches(&fakes), vec!["app:feature"]);
}

#[gpui::test]
async fn test_pull_counts_as_a_push(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    let _store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "mine", Some(0)).await;
    let _project = open_project(&fs, &[PROJECT], cx).await;
    fakes.github.take_requests();

    // `git pull` moves the tip to the upstream's, just as a push would.
    // That costs one extra lookup, which is accepted.
    set_branch(&fs, PROJECT, "feature", "theirs", Some(0));
    cx.run_until_parked();
    assert_eq!(take_searches(&fakes), vec!["app:feature"]);
}

#[gpui::test]
async fn test_push_follow_ups_and_their_end(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    let _store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "first", Some(0)).await;
    let _project = open_project(&fs, &[PROJECT], cx).await;
    fakes.github.take_requests();

    set_branch(&fs, PROJECT, "feature", "second", Some(0));
    cx.run_until_parked();
    assert_eq!(take_searches(&fakes).len(), 1, "right after the push");
    advance(9, cx);
    assert_eq!(take_searches(&fakes).len(), 0);
    advance(1, cx);
    assert_eq!(take_searches(&fakes).len(), 1, "after 10 seconds");
    advance(20, cx);
    assert_eq!(take_searches(&fakes).len(), 1, "after 30 seconds");
    advance(90, cx);
    assert_eq!(take_searches(&fakes).len(), 1, "after 2 minutes");
    advance(30 * 60, cx);
    assert_eq!(take_searches(&fakes).len(), 0);

    // A commit and a reset back to the pushed state is no new push.
    set_branch(&fs, PROJECT, "feature", "third", Some(1));
    cx.run_until_parked();
    set_branch(&fs, PROJECT, "feature", "second", Some(0));
    cx.run_until_parked();
    advance(5 * 60, cx);
    assert_eq!(take_searches(&fakes), Vec::<String>::new());
}

#[gpui::test]
async fn test_local_commits_are_no_push(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    let _store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "first", Some(0)).await;
    let _project = open_project(&fs, &[PROJECT], cx).await;
    fakes.github.take_requests();

    set_branch(&fs, PROJECT, "feature", "second", Some(1));
    cx.run_until_parked();
    advance(5 * 60, cx);
    assert_eq!(take_searches(&fakes), Vec::<String>::new());
}

/// Saves the metadata of a Thread whose agent session is `thread`.
fn save_thread(
    thread: &Entity<AcpThread>,
    folders: &[&str],
    created_at: DateTime<Utc>,
    cx: &mut TestAppContext,
) -> ThreadId {
    let thread_id = ThreadId::new();
    let session_id = thread.read_with(cx, |thread, _| thread.session_id().clone());
    let metadata = ThreadMetadata {
        thread_id,
        session_id: Some(session_id),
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

#[gpui::test]
async fn test_turn_end_looks_up_the_thread_branches_that_are_pushed(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_github_repository(&fakes, "octo", "lib");
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "app-tip", Some(0)).await;
    add_repository(&fs, OTHER, "lib", "feature", "lib-tip", Some(2)).await;
    let project = open_project(&fs, &[PROJECT, OTHER], cx).await;
    let connection = Rc::new(StubAgentConnection::new());
    let thread = cx
        .update(|cx| {
            connection
                .clone()
                .new_session(project.clone(), PathList::new(&[PROJECT, OTHER]), cx)
        })
        .await
        .unwrap();
    let thread_id = save_thread(&thread, &[PROJECT, OTHER], Utc::now(), cx);
    let turn = thread.update(cx, |thread, cx| thread.send_raw("Open a pull request", cx));
    let turn = cx.background_spawn(async move {
        turn.await.ok();
    });
    cx.run_until_parked();
    fakes.github.take_requests();

    // During the turn, the agent ran `gh pr create` for the pushed branch.
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest::open(12, "octo", "app", "feature", "app-tip"),
    );
    let session_id = thread.read_with(cx, |thread, _| thread.session_id().clone());
    connection.end_turn(session_id, acp::StopReason::EndTurn);
    cx.run_until_parked();
    turn.await;

    assert_eq!(take_searches(&fakes), vec!["app:feature"]);
    assert_eq!(
        linked(&store, thread_id, cx),
        vec!["project: octo/app#12 Open, discovered"]
    );
}

#[gpui::test]
async fn test_branch_of_a_recent_thread_is_looked_up_every_ten_minutes(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "tip", Some(0)).await;
    let _project = open_project(&fs, &[PROJECT], cx).await;
    let thread = create_thread(&[PROJECT], Utc::now(), cx);
    fakes.github.take_requests();

    advance(10 * 60 - 1, cx);
    assert_eq!(take_searches(&fakes), Vec::<String>::new());
    advance(1, cx);
    assert_eq!(take_searches(&fakes), vec!["app:feature"]);

    // Someone opens the pull request on github.com.
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest::open(12, "octo", "app", "feature", "tip"),
    );
    advance(10 * 60, cx);
    assert_eq!(take_searches(&fakes), vec!["app:feature"]);
    assert_eq!(
        linked(&store, thread, cx),
        vec!["project: octo/app#12 Open, discovered"]
    );
}

#[gpui::test]
async fn test_no_ten_minute_timer_for_old_threads_or_branches_not_on_github(
    cx: &mut TestAppContext,
) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_github_repository(&fakes, "octo", "lib");
    let _store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "app-tip", Some(0)).await;
    add_repository(&fs, OTHER, "lib", "local-only", "lib-tip", None).await;
    let _project = open_project(&fs, &[PROJECT, OTHER], cx).await;
    create_thread(&[PROJECT], Utc::now() - chrono::Duration::days(2), cx);
    create_thread(&[OTHER], Utc::now(), cx);
    fakes.github.take_requests();

    advance(30 * 60, cx);
    assert_eq!(take_searches(&fakes), Vec::<String>::new());
}

#[gpui::test]
async fn test_branches_looked_up_together_share_one_request(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_github_repository(&fakes, "octo", "lib");
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "app-tip", Some(0)).await;
    add_repository(&fs, OTHER, "lib", "fix", "lib-tip", Some(0)).await;
    let project = open_project(&fs, &[PROJECT, OTHER], cx).await;
    fakes.github.take_requests();

    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "lib",
        FakePullRequest::open(3, "octo", "lib", "fix", "lib-tip"),
    );
    advance(60, cx);
    store.update(cx, |store, cx| store.window_activated(cx));
    cx.run_until_parked();

    let requests = fakes.github.take_requests();
    assert_eq!(requests.len(), 1);
    let mut searched = searches(&requests);
    searched.sort();
    assert_eq!(searched, vec!["app:feature", "lib:fix"]);
    assert_eq!(
        status(&store, &repository(&project, PROJECT, cx), cx),
        "no pull request"
    );
    assert_eq!(
        status(&store, &repository(&project, OTHER, cx), cx),
        "octo/lib#3 Open, Mergeable"
    );
}

#[gpui::test]
async fn test_one_lookup_at_a_time_per_branch(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest::open(12, "octo", "app", "feature", "tip"),
    );
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "tip", Some(0)).await;
    let _project = open_project(&fs, &[PROJECT], cx).await;
    fakes.github.take_requests();

    // A focus lookup at one minute waits out a rate limit until 3.5 minutes,
    // past the open pull request's timer at 2 minutes.
    fakes.github.rate_limit_next_request(150);
    advance(60, cx);
    store.update(cx, |store, cx| store.window_activated(cx));
    cx.run_until_parked();
    assert_eq!(fakes.github.take_requests().len(), 1);

    advance(60, cx);
    advance(89, cx);
    assert_eq!(fakes.github.take_requests().len(), 0);
    advance(1, cx);
    assert_eq!(take_searches(&fakes), vec!["app:feature"]);
    advance(119, cx);
    assert_eq!(fakes.github.take_requests().len(), 0);
}

#[gpui::test]
async fn test_timers_pause_while_unfocused_without_a_paired_device(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest::open(12, "octo", "app", "feature", "tip"),
    );
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "tip", Some(0)).await;
    let _project = open_project(&fs, &[PROJECT], cx).await;
    let window = WindowId::from(1);
    let set_window_active = |active: bool, cx: &mut TestAppContext| {
        store.update(cx, |store, cx| {
            store.window_activation_changed(window, active, cx)
        });
        cx.run_until_parked();
    };
    set_window_active(true, cx);
    fakes.github.take_requests();

    set_window_active(false, cx);
    advance(30 * 60, cx);
    assert_eq!(fakes.github.take_requests().len(), 0);

    // Coming back runs the lookup that was due, once.
    set_window_active(true, cx);
    assert_eq!(take_searches(&fakes), vec!["app:feature"]);

    // A connected Paired Device keeps the timers running.
    set_window_active(false, cx);
    store.update(cx, |store, cx| store.set_paired_device_connected(true, cx));
    advance(2 * 60, cx);
    assert_eq!(take_searches(&fakes), vec!["app:feature"]);

    store.update(cx, |store, cx| store.set_paired_device_connected(false, cx));
    advance(10 * 60, cx);
    assert_eq!(fakes.github.take_requests().len(), 0);
}

/// The numbers of the pull requests each request read by number, alone or
/// batched with others.
fn reads(requests: &[FakeRequest]) -> Vec<Vec<u64>> {
    requests
        .iter()
        .filter_map(|request| {
            let variables = request.variables.as_ref()?;
            match request.operation.as_deref()? {
                "PullRequestByNumber" => Some(vec![variables.get("number")?.as_u64()?]),
                "BatchedPullRequestsByNumber" => {
                    let mut numbers = (0..)
                        .map_while(|index| variables.get(format!("number{index}"))?.as_u64())
                        .collect::<Vec<_>>();
                    numbers.sort();
                    Some(numbers)
                }
                _ => None,
            }
        })
        .collect()
}

fn take_reads(fakes: &FakeGitHubDependencies) -> Vec<Vec<u64>> {
    reads(&fakes.github.take_requests())
}

fn set_last_active(thread_id: ThreadId, at: DateTime<Utc>, cx: &mut TestAppContext) {
    cx.update(|cx| {
        ThreadMetadataStore::global(cx).update(cx, |store, cx| {
            let mut metadata = store
                .entry(thread_id)
                .expect("the Thread should exist")
                .clone();
            // Not `interacted_at`: a sent message would move the Thread
            // Branch to the checked-out branch.
            metadata.updated_at = at;
            store.save(metadata, cx);
        })
    });
    cx.run_until_parked();
}

fn sorted_links(
    store: &Entity<PullRequestStore>,
    thread_id: ThreadId,
    cx: &mut TestAppContext,
) -> Vec<String> {
    let mut links = linked(store, thread_id, cx);
    links.sort();
    links
}

#[gpui::test]
async fn test_linked_pull_requests_due_together_are_read_in_one_request(cx: &mut TestAppContext) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    add_github_repository(&fakes, "octo", "lib");
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest::open(12, "octo", "app", "feature", "app-tip"),
    );
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "lib",
        FakePullRequest::open(3, "octo", "lib", "fix", "lib-tip"),
    );
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "app-tip", Some(0)).await;
    add_repository(&fs, OTHER, "lib", "fix", "lib-tip", Some(0)).await;
    let project = open_project(&fs, &[PROJECT, OTHER], cx).await;
    let thread = create_thread(&[PROJECT, OTHER], Utc::now(), cx);
    assert_eq!(
        sorted_links(&store, thread, cx),
        vec![
            "other: octo/lib#3 Open, discovered",
            "project: octo/app#12 Open, discovered",
        ]
    );
    fakes.github.take_requests();

    focus(&store, cx);
    assert_eq!(take_reads(&fakes), vec![vec![3, 12]]);
    advance(2 * 60, cx);
    assert_eq!(take_reads(&fakes), vec![vec![3, 12]]);

    // With the project closed, only the links themselves are read.
    cx.update(|_| drop(project));
    cx.run_until_parked();
    fakes.github.take_requests();
    advance(2 * 60, cx);
    assert_eq!(take_reads(&fakes), vec![vec![3, 12]]);
}

/// Opens `app` on `feature` with pull request #12, gives it a Thread last
/// active 49 hours ago, then checks out a branch without a pull request.
async fn idle_thread_setup(
    cx: &mut TestAppContext,
) -> (
    FakeGitHubDependencies,
    Entity<PullRequestStore>,
    Arc<FakeFs>,
    Entity<Project>,
    ThreadId,
) {
    let fakes = init_thread_test(cx);
    add_github_repository(&fakes, "octo", "app");
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest::open(12, "octo", "app", "feature", "tip"),
    );
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    add_repository(&fs, PROJECT, "app", "feature", "tip", Some(0)).await;
    let project = open_project(&fs, &[PROJECT], cx).await;
    let thread = create_thread(&[PROJECT], Utc::now() - chrono::Duration::hours(49), cx);
    assert_eq!(
        linked(&store, thread, cx),
        vec!["project: octo/app#12 Open, discovered"]
    );
    set_branch(&fs, PROJECT, "other", "other-tip", None);
    cx.run_until_parked();
    fakes.github.take_requests();
    (fakes, store, fs, project, thread)
}

#[gpui::test]
async fn test_pull_request_of_an_idle_thread_is_read_every_twenty_minutes(cx: &mut TestAppContext) {
    let (fakes, store, _fs, _project, thread) = idle_thread_setup(cx).await;

    advance(2 * 60, cx);
    assert_eq!(take_reads(&fakes), Vec::<Vec<u64>>::new());
    advance(18 * 60 - 1, cx);
    assert_eq!(take_reads(&fakes), Vec::<Vec<u64>>::new());
    advance(1, cx);
    assert_eq!(take_reads(&fakes), vec![vec![12]]);

    focus(&store, cx);
    assert_eq!(take_reads(&fakes), vec![vec![12]]);

    // Working in the Thread again brings back the 2-minute poll.
    set_last_active(thread, Utc::now(), cx);
    assert_eq!(take_reads(&fakes), Vec::<Vec<u64>>::new());
    advance(2 * 60, cx);
    assert_eq!(take_reads(&fakes), vec![vec![12]]);
    advance(2 * 60, cx);
    assert_eq!(take_reads(&fakes), vec![vec![12]]);
}

#[gpui::test]
async fn test_idle_thread_link_without_its_repository_is_read_every_twenty_minutes(
    cx: &mut TestAppContext,
) {
    let (fakes, _store, _fs, project, thread) = idle_thread_setup(cx).await;

    cx.update(|_| drop(project));
    cx.run_until_parked();
    assert_eq!(take_reads(&fakes), vec![vec![12]]);
    advance(2 * 60, cx);
    assert_eq!(take_reads(&fakes), Vec::<Vec<u64>>::new());
    advance(18 * 60, cx);
    assert_eq!(take_reads(&fakes), vec![vec![12]]);

    set_last_active(thread, Utc::now(), cx);
    advance(2 * 60, cx);
    assert_eq!(take_reads(&fakes), vec![vec![12]]);
}

#[gpui::test]
async fn test_pull_request_open_in_a_tab_keeps_its_two_minute_poll(cx: &mut TestAppContext) {
    let (fakes, store, _fs, _project, _thread) = idle_thread_setup(cx).await;

    let view = cx.new(|_| ());
    store.update(cx, |store, cx| {
        store.view_pull_request(pull_request_key("app", 12), &view, cx)
    });
    cx.run_until_parked();
    assert_eq!(take_reads(&fakes), vec![vec![12]]);
    advance(2 * 60, cx);
    assert_eq!(take_reads(&fakes), vec![vec![12]]);
    advance(2 * 60, cx);
    assert_eq!(take_reads(&fakes), vec![vec![12]]);

    // Closing the tab leaves the idle Thread's 20-minute poll.
    cx.update(|_| drop(view));
    cx.run_until_parked();
    advance(2 * 60, cx);
    assert_eq!(take_reads(&fakes), Vec::<Vec<u64>>::new());
}
