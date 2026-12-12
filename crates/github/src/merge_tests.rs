use std::sync::Arc;

use fs::FakeFs;
use git::repository::{Upstream, UpstreamTracking, UpstreamTrackingStatus};
use gpui::{Entity, TestAppContext};
use pretty_assertions::assert_eq;
use project::Project;
use serde_json::json;
use util::path;

use crate::pull_request_store_tests::{add_github_repository, describe, init_test, start_store};
use crate::test_support::{FakeGitHubDependencies, FakeMergeSettings, FakePullRequest};
use crate::{
    AutoMerge, GitHubRepository, MergeAction, MergeBlocker, MergeError, MergeMethod, MergeOptions,
    PullRequestKey, PullRequestStore, UnpushedCommits,
};

const DOT_GIT: &str = path!("/project/.git");

fn key() -> PullRequestKey {
    PullRequestKey {
        repository: GitHubRepository::new("github.com", "octo", "app"),
        number: 12,
    }
}

/// GitHub has `octo/app` with open pull request #12 from `feature` at `tip`.
fn setup(cx: &mut TestAppContext) -> FakeGitHubDependencies {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    add_github_repository(&fakes, "octo", "app");
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest::open(12, "octo", "app", "feature", "tip"),
    );
    fakes
}

/// Opens a project with `feature` checked out at `tip`, tracking
/// `origin/feature` with `ahead` commits not pushed, or with no upstream.
async fn open_project(
    tip: &str,
    ahead: Option<u32>,
    cx: &mut TestAppContext,
) -> (Arc<FakeFs>, Entity<Project>) {
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/project"), json!({ ".git": {}, "file.txt": "" }))
        .await;
    fs.with_git_state(DOT_GIT.as_ref(), true, |state| {
        state.branches.insert("feature".into());
        if let Some(ahead) = ahead {
            state.branch_upstreams.insert(
                "feature".into(),
                Upstream {
                    ref_name: "refs/remotes/origin/feature".into(),
                    tracking: UpstreamTracking::Tracked(UpstreamTrackingStatus {
                        ahead,
                        behind: 0,
                    }),
                },
            );
        }
        state.current_branch_name = Some("feature".into());
        state.refs.insert("HEAD".into(), tip.to_string());
        state
            .remotes
            .insert("origin".into(), "git@github.com:octo/app.git".into());
    })
    .unwrap();
    let project = Project::test(fs.clone(), [path!("/project").as_ref()], cx).await;
    cx.run_until_parked();
    (fs, project)
}

async fn merge_options(
    store: &Entity<PullRequestStore>,
    cx: &mut TestAppContext,
) -> Result<MergeOptions, MergeError> {
    let task = store.update(cx, |store, cx| store.merge_options(&key(), cx));
    let options = task.await;
    cx.run_until_parked();
    options
}

async fn merge(
    store: &Entity<PullRequestStore>,
    method: MergeMethod,
    expected_head_sha: &str,
    cx: &mut TestAppContext,
) -> Result<(), MergeError> {
    let task = store.update(cx, |store, cx| {
        store.merge_pull_request(&key(), method, expected_head_sha, cx)
    });
    let result = task.await;
    cx.run_until_parked();
    result
}

fn shown(store: &Entity<PullRequestStore>, cx: &mut TestAppContext) -> String {
    store.read_with(cx, |store, _| {
        store
            .pull_request(&key())
            .map(|pull_request| describe(&crate::BranchPullRequest::PullRequest(pull_request)))
            .unwrap_or_default()
    })
}

#[gpui::test]
async fn test_only_allowed_methods_are_offered_and_the_last_one_used_is_the_default(
    cx: &mut TestAppContext,
) {
    let fakes = setup(cx);
    fakes.github.set_merge_settings(
        "github.com",
        "octo",
        "app",
        FakeMergeSettings {
            merge_commit_allowed: false,
            ..FakeMergeSettings::default()
        },
    );
    let store = start_store(&fakes, cx);
    let (_fs, _project) = open_project("tip", Some(0), cx).await;

    let options = merge_options(&store, cx).await.unwrap();
    assert_eq!(
        options.allowed_methods,
        vec![MergeMethod::Squash, MergeMethod::Rebase]
    );
    assert_eq!(options.default_method, Some(MergeMethod::Squash));
    assert_eq!(options.blocker, None);
    assert_eq!(options.auto_merge, AutoMerge::Unavailable);

    merge(&store, MergeMethod::Rebase, "tip", cx).await.unwrap();
    assert_eq!(shown(&store, cx), "octo/app#12 Merged, Mergeable");
    let options = merge_options(&store, cx).await.unwrap();
    assert_eq!(options.default_method, Some(MergeMethod::Rebase));
    assert_eq!(
        options.blocker,
        Some(MergeBlocker::NotOpen(crate::PullRequestState::Merged))
    );

    // The last method is stored, so a new store starts with it.
    let store = start_store(&fakes, cx);
    cx.run_until_parked();
    assert_eq!(
        merge_options(&store, cx).await.unwrap().default_method,
        Some(MergeMethod::Rebase)
    );

    // Once the repository stops allowing it, the first allowed method is the default.
    fakes.github.set_merge_settings(
        "github.com",
        "octo",
        "app",
        FakeMergeSettings {
            rebase_merge_allowed: false,
            ..FakeMergeSettings::default()
        },
    );
    let options = merge_options(&store, cx).await.unwrap();
    assert_eq!(
        options.allowed_methods,
        vec![MergeMethod::Merge, MergeMethod::Squash]
    );
    assert_eq!(options.default_method, Some(MergeMethod::Merge));
}

#[gpui::test]
async fn test_merge_sends_the_method_and_the_loaded_head(cx: &mut TestAppContext) {
    let fakes = setup(cx);
    let store = start_store(&fakes, cx);
    let (_fs, _project) = open_project("tip", Some(0), cx).await;
    assert_eq!(shown(&store, cx), "octo/app#12 Open, Mergeable");
    fakes.github.take_requests();

    merge(&store, MergeMethod::Squash, "tip", cx).await.unwrap();

    let merge_request = fakes
        .github
        .requests()
        .into_iter()
        .find(|request| request.method == "PUT")
        .unwrap();
    assert_eq!(
        merge_request.url,
        "https://api.github.com/repos/octo/app/pulls/12/merge"
    );
    assert_eq!(
        merge_request.body,
        Some(json!({ "merge_method": "squash", "sha": "tip" }))
    );
    assert_eq!(
        merge_request.authorization.as_deref(),
        Some("Bearer env-token")
    );
    // The pull request is read again right away.
    assert_eq!(shown(&store, cx), "octo/app#12 Merged, Mergeable");
}

#[gpui::test]
async fn test_merge_fails_when_the_head_moved_after_loading(cx: &mut TestAppContext) {
    let fakes = setup(cx);
    let store = start_store(&fakes, cx);
    let (_fs, _project) = open_project("tip", Some(0), cx).await;
    assert_eq!(shown(&store, cx), "octo/app#12 Open, Mergeable");

    fakes
        .github
        .update_pull_request("github.com", "octo", "app", 12, |pull_request| {
            pull_request.head_sha = "pushed-later".into();
        });
    let error = merge(&store, MergeMethod::Merge, "tip", cx)
        .await
        .unwrap_err();
    assert_eq!(error, MergeError::HeadMoved);
    assert_eq!(
        error.to_string(),
        "New commits were pushed to the pull request after Zed loaded it. \
         Review them and try again."
    );
    assert_eq!(shown(&store, cx), "octo/app#12 Open, Mergeable");
}

#[gpui::test]
async fn test_merge_errors(cx: &mut TestAppContext) {
    let fakes = setup(cx);
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest {
            mergeable: "CONFLICTING",
            merge_state_status: "DIRTY",
            ..FakePullRequest::open(13, "octo", "app", "other", "other-tip")
        },
    );
    let store = start_store(&fakes, cx);

    let conflicting = PullRequestKey {
        number: 13,
        ..key()
    };
    let task = store.update(cx, |store, cx| store.merge_options(&conflicting, cx));
    assert_eq!(task.await.unwrap().blocker, Some(MergeBlocker::Conflicts));
    let task = store.update(cx, |store, cx| {
        store.merge_pull_request(&conflicting, MergeMethod::Merge, "other-tip", cx)
    });
    assert_eq!(
        task.await,
        Err(MergeError::NotMergeable(
            "Pull Request is not mergeable".into()
        ))
    );

    fakes.github.set_merge_settings(
        "github.com",
        "octo",
        "app",
        FakeMergeSettings {
            squash_merge_allowed: false,
            ..FakeMergeSettings::default()
        },
    );
    assert_eq!(
        merge(&store, MergeMethod::Squash, "tip", cx).await,
        Err(MergeError::NotMergeable(
            "squash merges are not allowed on this repository.".into()
        ))
    );

    fakes.github.forbid_merges("github.com", "octo", "app");
    let error = merge(&store, MergeMethod::Merge, "tip", cx)
        .await
        .unwrap_err();
    assert_eq!(error, MergeError::NoPermission);
    assert_eq!(
        error.to_string(),
        "Your token isn't allowed to do this in the repository."
    );

    let missing = PullRequestKey {
        repository: GitHubRepository::new("github.com", "octo", "gone"),
        number: 1,
    };
    let task = store.update(cx, |store, cx| {
        store.merge_pull_request(&missing, MergeMethod::Merge, "tip", cx)
    });
    assert_eq!(task.await, Err(MergeError::NotFound));

    fakes.env.remove("GH_TOKEN");
    let task = store.update(cx, |store, cx| {
        store.merge_pull_request(
            &PullRequestKey {
                repository: GitHubRepository::new("example.ghe.com", "octo", "app"),
                number: 12,
            },
            MergeMethod::Merge,
            "tip",
            cx,
        )
    });
    assert_eq!(
        task.await,
        Err(MergeError::MissingToken("example.ghe.com".into()))
    );
}

#[gpui::test]
async fn test_unpushed_commits(cx: &mut TestAppContext) {
    let unpushed = async |tip: &str, ahead: Option<u32>, cx: &mut TestAppContext| {
        let fakes = setup(cx);
        let store = start_store(&fakes, cx);
        let (_fs, project) = open_project(tip, ahead, cx).await;
        let unpushed = store.read_with(cx, |store, _| store.unpushed_commits(&key()));
        cx.update(|_| drop(project));
        unpushed
    };

    // The pull request's head is the branch tip.
    assert_eq!(unpushed("tip", Some(0), cx).await, None);
    // Pushed, but the pull request wasn't read since: the head pin covers it.
    assert_eq!(unpushed("newer", Some(0), cx).await, None);

    let two = unpushed("local", Some(2), cx).await.unwrap();
    assert_eq!(
        two,
        UnpushedCommits {
            branch: "feature".into(),
            count: Some(2),
        }
    );
    assert_eq!(two.label(), "2 commits not pushed");

    let no_upstream = unpushed("local", None, cx).await.unwrap();
    assert_eq!(no_upstream.count, None);
    assert_eq!(no_upstream.label(), "Commits not pushed");
}

#[gpui::test]
async fn test_auto_merge_is_offered_only_when_pending_checks_are_the_only_blocker(
    cx: &mut TestAppContext,
) {
    let fakes = setup(cx);
    let set = |checks: Option<&'static str>,
               review_decision: Option<&'static str>,
               merge_state_status: &'static str| {
        fakes
            .github
            .update_pull_request("github.com", "octo", "app", 12, |pull_request| {
                pull_request.checks = checks;
                pull_request.review_decision = review_decision;
                pull_request.merge_state_status = merge_state_status;
            });
    };
    let store = start_store(&fakes, cx);

    set(Some("PENDING"), Some("REVIEW_REQUIRED"), "BLOCKED");
    let options = merge_options(&store, cx).await.unwrap();
    assert_eq!(options.blocker, Some(MergeBlocker::ReviewRequired));
    assert_eq!(options.auto_merge, AutoMerge::Unavailable);

    set(Some("FAILURE"), Some("APPROVED"), "BLOCKED");
    let options = merge_options(&store, cx).await.unwrap();
    assert_eq!(options.blocker, Some(MergeBlocker::FailingChecks));
    assert_eq!(options.auto_merge, AutoMerge::Unavailable);

    // Checks still running but not required: merging works now.
    set(Some("PENDING"), None, "UNSTABLE");
    let options = merge_options(&store, cx).await.unwrap();
    assert_eq!(options.blocker, None);
    assert_eq!(options.auto_merge, AutoMerge::Unavailable);

    set(Some("PENDING"), Some("APPROVED"), "BLOCKED");
    let options = merge_options(&store, cx).await.unwrap();
    assert_eq!(options.blocker, Some(MergeBlocker::PendingChecks));
    assert_eq!(options.auto_merge, AutoMerge::Available);

    fakes.github.take_requests();
    let task = store.update(cx, |store, cx| {
        store.enable_auto_merge(&options, MergeMethod::Squash, "tip", cx)
    });
    task.await.unwrap();
    let requests = fakes.github.take_requests();
    assert_eq!(
        requests[0].variables,
        Some(json!({
            "pullRequestId": "PR_github.com/octo/app/12",
            "mergeMethod": "SQUASH",
            "expectedHeadOid": "tip",
        }))
    );
    let options = merge_options(&store, cx).await.unwrap();
    assert_eq!(
        options.auto_merge,
        AutoMerge::Enabled {
            method: Some(MergeMethod::Squash),
            can_disable: true,
        }
    );
    // Enabling auto-merge also sets the repository's default method.
    assert_eq!(options.default_method, Some(MergeMethod::Squash));

    fakes.github.take_requests();
    let task = store.update(cx, |store, cx| store.disable_auto_merge(&options, cx));
    task.await.unwrap();
    assert_eq!(
        fakes.github.take_requests()[0].variables,
        Some(json!({ "pullRequestId": "PR_github.com/octo/app/12" }))
    );
    assert_eq!(
        merge_options(&store, cx).await.unwrap().auto_merge,
        AutoMerge::Available
    );

    // The head moved since the dialog loaded it.
    let task = store.update(cx, |store, cx| {
        store.enable_auto_merge(&options, MergeMethod::Squash, "old-tip", cx)
    });
    assert_eq!(
        task.await,
        Err(MergeError::NotMergeable(
            "Head sha didn't match expected head ref".into()
        ))
    );

    fakes.github.forbid_merges("github.com", "octo", "app");
    let task = store.update(cx, |store, cx| {
        store.enable_auto_merge(&options, MergeMethod::Squash, "tip", cx)
    });
    assert_eq!(task.await, Err(MergeError::NoPermission));
}

#[gpui::test]
async fn test_delete_remote_branch_after_merging(cx: &mut TestAppContext) {
    let fakes = setup(cx);
    let store = start_store(&fakes, cx);
    let (fs, _project) = open_project("tip", Some(0), cx).await;

    let options = merge_options(&store, cx).await.unwrap();
    assert!(!options.deletes_branch_on_merge);
    assert_eq!(
        options.head_branch,
        Some((
            GitHubRepository::new("github.com", "octo", "app"),
            "feature".into()
        ))
    );
    merge(&store, MergeMethod::Merge, "tip", cx).await.unwrap();

    fakes.github.take_requests();
    let task = store.update(cx, |store, cx| store.delete_remote_branch(&options, cx));
    task.await.unwrap();
    assert_eq!(fakes.github.deleted_branches(), ["octo/app:feature"]);
    let requests = fakes.github.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "DELETE");
    assert_eq!(
        requests[0].url,
        "https://api.github.com/repos/octo/app/git/refs/heads/feature"
    );
    // The local branch is left alone.
    fs.with_git_state(DOT_GIT.as_ref(), false, |state| {
        assert!(state.branches.contains("feature"));
        assert_eq!(state.current_branch_name.as_deref(), Some("feature"));
    })
    .unwrap();

    fakes.github.forbid_merges("github.com", "octo", "app");
    let task = store.update(cx, |store, cx| store.delete_remote_branch(&options, cx));
    assert_eq!(task.await, Err(MergeError::NoPermission));

    fakes.github.set_merge_settings(
        "github.com",
        "octo",
        "app",
        FakeMergeSettings {
            delete_branch_on_merge: true,
            ..FakeMergeSettings::default()
        },
    );
    assert!(
        merge_options(&store, cx)
            .await
            .unwrap()
            .deletes_branch_on_merge
    );
}

async fn run_merge_action(
    store: &Entity<PullRequestStore>,
    action: MergeAction,
    unpushed_confirmed: bool,
    cx: &mut TestAppContext,
) -> Result<(), MergeError> {
    let task = store.update(cx, |store, cx| {
        store.run_merge_action(&key(), action, unpushed_confirmed, cx)
    });
    let result = task.await;
    cx.run_until_parked();
    result
}

fn merges(fakes: &FakeGitHubDependencies) -> usize {
    fakes
        .github
        .requests()
        .iter()
        .filter(|request| request.method == "PUT")
        .count()
}

#[gpui::test]
async fn test_merge_actions_run_only_as_the_merge_dialog_allows(cx: &mut TestAppContext) {
    let fakes = setup(cx);
    fakes.github.set_merge_settings(
        "github.com",
        "octo",
        "app",
        FakeMergeSettings {
            rebase_merge_allowed: false,
            ..FakeMergeSettings::default()
        },
    );
    let store = start_store(&fakes, cx);
    let (_fs, _project) = open_project("local", Some(2), cx).await;
    let merge_action = |method| MergeAction::Merge {
        method,
        expected_head_sha: "tip".into(),
    };

    let not_allowed = run_merge_action(&store, merge_action(MergeMethod::Rebase), true, cx)
        .await
        .unwrap_err();
    assert_eq!(
        not_allowed,
        MergeError::MethodNotAllowed(MergeMethod::Rebase)
    );
    assert_eq!(
        not_allowed.to_string(),
        "The repository doesn't allow \"Rebase and merge\"."
    );

    let unconfirmed = run_merge_action(&store, merge_action(MergeMethod::Squash), false, cx)
        .await
        .unwrap_err();
    assert_eq!(
        unconfirmed,
        MergeError::UnpushedCommits(UnpushedCommits {
            branch: "feature".into(),
            count: Some(2),
        })
    );
    assert_eq!(
        unconfirmed.to_string(),
        "2 commits not pushed on feature. The pull request doesn't have them. \
         Confirm merging without them."
    );

    fakes
        .github
        .update_pull_request("github.com", "octo", "app", 12, |pull_request| {
            pull_request.review_decision = Some("REVIEW_REQUIRED");
            pull_request.merge_state_status = "BLOCKED";
        });
    let blocked = run_merge_action(&store, merge_action(MergeMethod::Squash), true, cx)
        .await
        .unwrap_err();
    assert_eq!(blocked, MergeError::Blocked(MergeBlocker::ReviewRequired));
    assert_eq!(blocked.to_string(), "An approving review is required.");
    assert_eq!(
        run_merge_action(&store, MergeAction::DisableAutoMerge, false, cx).await,
        Err(MergeError::AutoMergeOff)
    );
    assert_eq!(merges(&fakes), 0, "nothing was merged");

    fakes
        .github
        .update_pull_request("github.com", "octo", "app", 12, |pull_request| {
            pull_request.review_decision = None;
            pull_request.merge_state_status = "CLEAN";
        });
    run_merge_action(&store, merge_action(MergeMethod::Squash), true, cx)
        .await
        .unwrap();
    assert_eq!(merges(&fakes), 1);
}

#[gpui::test]
async fn test_auto_merge_actions_run_only_as_the_merge_dialog_allows(cx: &mut TestAppContext) {
    let fakes = setup(cx);
    let store = start_store(&fakes, cx);
    let (_fs, _project) = open_project("local", Some(1), cx).await;
    let enable = MergeAction::EnableAutoMerge {
        method: MergeMethod::Squash,
        expected_head_sha: "tip".into(),
    };

    let unavailable = run_merge_action(&store, enable.clone(), true, cx)
        .await
        .unwrap_err();
    assert_eq!(unavailable, MergeError::AutoMergeUnavailable);
    assert_eq!(
        unavailable.to_string(),
        "Auto-merge isn't available: GitHub offers it only while required checks are pending."
    );

    fakes
        .github
        .update_pull_request("github.com", "octo", "app", 12, |pull_request| {
            pull_request.checks = Some("PENDING");
            pull_request.review_decision = Some("APPROVED");
            pull_request.merge_state_status = "BLOCKED";
        });
    assert!(matches!(
        run_merge_action(&store, enable.clone(), false, cx).await,
        Err(MergeError::UnpushedCommits(_))
    ));
    run_merge_action(&store, enable.clone(), true, cx)
        .await
        .unwrap();
    assert!(matches!(
        merge_options(&store, cx).await.unwrap().auto_merge,
        AutoMerge::Enabled { .. }
    ));

    run_merge_action(&store, MergeAction::DisableAutoMerge, false, cx)
        .await
        .unwrap();
    assert_eq!(
        merge_options(&store, cx).await.unwrap().auto_merge,
        AutoMerge::Available
    );
    let off = run_merge_action(&store, MergeAction::DisableAutoMerge, false, cx)
        .await
        .unwrap_err();
    assert_eq!(off, MergeError::AutoMergeOff);
    assert_eq!(
        off.to_string(),
        "Auto-merge isn't on for this pull request."
    );
}
