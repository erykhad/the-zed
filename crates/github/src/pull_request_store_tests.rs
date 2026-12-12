use std::sync::Arc;
use std::time::Duration;

use fs::FakeFs;
use git::GitHostingProviderRegistry;
use git::repository::{Upstream, UpstreamTracking, UpstreamTrackingStatus};
use gpui::{AppContext as _, Entity, TestAppContext, UpdateGlobal as _};
use http_client::{AsyncBody, FakeHttpClient, Response};
use pretty_assertions::assert_eq;
use project::Project;
use project::git_store::Repository;
use serde_json::json;
use settings::SettingsStore;
use util::path;

use crate::test_support::{
    FakeGitHubDependencies, FakePullRequest, FakeRepository, FakeRequest, FakeReviewConversation,
};
use crate::{
    BranchPullRequest, ChecksStatus, GitHubRepository, Mergeability, PullRequestKey,
    PullRequestState, PullRequestStore, ReviewDecision,
};

const DOT_GIT: &str = path!("/project/.git");

pub(crate) fn init_test(cx: &mut TestAppContext) -> FakeGitHubDependencies {
    zlog::init_test();
    cx.update(|cx| {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);
        cx.set_global(db::AppDatabase::test_new());
        GitHostingProviderRegistry::default_global(cx);
        git_hosting_providers::init(cx);
    });
    FakeGitHubDependencies::new()
}

pub(crate) fn start_store(
    fakes: &FakeGitHubDependencies,
    cx: &mut TestAppContext,
) -> Entity<PullRequestStore> {
    cx.update(|cx| PullRequestStore::init_global(fakes.dependencies(), cx))
}

pub(crate) fn add_github_repository(fakes: &FakeGitHubDependencies, owner: &str, name: &str) {
    fakes.github.add_repository(
        "github.com",
        owner,
        name,
        FakeRepository {
            default_branch: "main".into(),
            parent: None,
        },
    );
}

pub(crate) fn tracked_upstream(ref_name: &str) -> Upstream {
    Upstream {
        ref_name: ref_name.to_string().into(),
        tracking: UpstreamTracking::Tracked(UpstreamTrackingStatus {
            ahead: 0,
            behind: 0,
        }),
    }
}

/// Opens a project whose repository has `branch` checked out at `tip`, with
/// the given remotes. The branch tracks `origin/<branch>` when `origin` exists.
pub(crate) async fn open_project(
    branch: Option<&str>,
    tip: &str,
    remotes: &[(&str, &str)],
    cx: &mut TestAppContext,
) -> (Arc<FakeFs>, Entity<Project>, Entity<Repository>) {
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/project"), json!({ ".git": {}, "file.txt": "" }))
        .await;
    fs.with_git_state(DOT_GIT.as_ref(), true, |state| {
        if let Some(branch) = branch {
            state.branches.insert(branch.to_string());
            if remotes.iter().any(|(name, _)| *name == "origin") {
                state.branch_upstreams.insert(
                    branch.to_string(),
                    tracked_upstream(&format!("refs/remotes/origin/{branch}")),
                );
            }
        }
        state.current_branch_name = branch.map(ToString::to_string);
        state.refs.insert("HEAD".into(), tip.to_string());
        for (name, url) in remotes {
            state.remotes.insert(name.to_string(), url.to_string());
        }
    })
    .unwrap();
    let project = Project::test(fs.clone(), [path!("/project").as_ref()], cx).await;
    cx.run_until_parked();
    let repository = project.read_with(cx, |project, cx| {
        project
            .git_store()
            .read(cx)
            .repositories()
            .values()
            .next()
            .expect("the project should have a repository")
            .clone()
    });
    (fs, project, repository)
}

/// The requests that read a pull request by number, leaving out its Review
/// Conversations and PR Comments, which a view also reads.
fn pull_request_reads(requests: Vec<FakeRequest>) -> Vec<FakeRequest> {
    requests
        .into_iter()
        .filter(|request| {
            matches!(
                request.operation.as_deref(),
                Some("PullRequestByNumber" | "BatchedPullRequestsByNumber")
            )
        })
        .collect()
}

fn status(
    store: &Entity<PullRequestStore>,
    repository: &Entity<Repository>,
    cx: &mut TestAppContext,
) -> BranchPullRequest {
    store.read_with(cx, |store, _| store.branch_pull_request(repository))
}

/// A one-line summary of a status, so expectations read like the badge.
pub(crate) fn describe(status: &BranchPullRequest) -> String {
    match status {
        BranchPullRequest::NotApplicable => "not applicable".into(),
        BranchPullRequest::MissingToken { host } => format!("missing token for {host}"),
        BranchPullRequest::Loading => "loading".into(),
        BranchPullRequest::NoPullRequest => "no pull request".into(),
        BranchPullRequest::PullRequest(pull_request) => {
            let mut description = format!(
                "{}/{}#{} {:?}",
                pull_request.key.repository.owner,
                pull_request.key.repository.name,
                pull_request.key.number,
                pull_request.state
            );
            if let Some(checks) = pull_request.checks {
                description.push_str(&format!(", checks {checks:?}"));
            }
            if let Some(review_decision) = pull_request.review_decision {
                description.push_str(&format!(", {review_decision:?}"));
            }
            description.push_str(&format!(", {:?}", pull_request.mergeability));
            description
        }
    }
}

fn describe_status(
    store: &Entity<PullRequestStore>,
    repository: &Entity<Repository>,
    cx: &mut TestAppContext,
) -> String {
    describe(&status(store, repository, cx))
}

#[gpui::test]
async fn test_open_pull_request_of_checked_out_branch(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    add_github_repository(&fakes, "octo", "app");
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest {
            checks: Some("SUCCESS"),
            review_decision: Some("APPROVED"),
            ..FakePullRequest::open(12, "octo", "app", "feature", "tip")
        },
    );
    let store = start_store(&fakes, cx);
    let (_fs, _project, repository) = open_project(
        Some("feature"),
        "tip",
        &[("origin", "git@github.com:octo/app.git")],
        cx,
    )
    .await;

    assert_eq!(
        describe_status(&store, &repository, cx),
        "octo/app#12 Open, checks Passing, Approved, Mergeable"
    );
    let pull_request = status(&store, &repository, cx)
        .pull_request()
        .cloned()
        .unwrap();
    assert_eq!(pull_request.url, "https://github.com/octo/app/pull/12");

    let requests = fakes.github.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].url, "https://api.github.com/graphql");
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer env-token")
    );
    assert_eq!(
        requests[0].variables,
        Some(json!({ "owner": "octo", "name": "app", "head": "feature" }))
    );
}

#[gpui::test]
async fn test_parses_github_pull_request_fields(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    let response = json!({
        "data": {
            "repository": {
                "defaultBranchRef": { "name": "main" },
                "pullRequests": {
                    "nodes": [
                        null,
                        {
                            "number": 42,
                            "title": "Add the thing",
                            "body": "Adds **the thing**.\n\nFixes #7",
                            "url": "https://github.com/octo/app/pull/42",
                            "state": "OPEN",
                            "isDraft": true,
                            "headRefName": "feature",
                            "headRefOid": "0123abc",
                            "headRepository": { "name": "app", "owner": { "login": "Octo" } },
                            "reviewDecision": "CHANGES_REQUESTED",
                            "mergeable": "CONFLICTING",
                            "reviewThreads": {
                                "pageInfo": { "hasNextPage": false, "endCursor": null },
                                "nodes": [
                                    { "isResolved": false },
                                    { "isResolved": true },
                                    null,
                                    { "isResolved": false }
                                ]
                            },
                            "commits": {
                                "nodes": [
                                    { "commit": { "statusCheckRollup": { "state": "FAILURE" } } }
                                ]
                            }
                        }
                    ]
                },
                "parent": null
            }
        }
    })
    .to_string();
    let http_client = FakeHttpClient::create(move |_| {
        let response = response.clone();
        async move {
            Ok(Response::builder()
                .status(200)
                .body(AsyncBody::from(response))?)
        }
    });
    let store = cx.update(|cx| {
        PullRequestStore::init_global(fakes.dependencies_with_http_client(http_client), cx)
    });
    let (_fs, _project, repository) = open_project(
        Some("feature"),
        "tip",
        &[("origin", "https://github.com/octo/app.git")],
        cx,
    )
    .await;

    let pull_request = status(&store, &repository, cx)
        .pull_request()
        .cloned()
        .expect("the draft pull request should be found");
    assert_eq!(pull_request.key.number, 42);
    assert_eq!(pull_request.title, "Add the thing");
    assert_eq!(pull_request.state, PullRequestState::Draft);
    assert_eq!(pull_request.checks, Some(ChecksStatus::Failing));
    assert_eq!(
        pull_request.review_decision,
        Some(ReviewDecision::ChangesRequested)
    );
    assert_eq!(pull_request.mergeability, Mergeability::Conflicting);
    assert_eq!(pull_request.head_sha, "0123abc");
    assert_eq!(pull_request.body, "Adds **the thing**.\n\nFixes #7");
    assert_eq!(pull_request.unresolved_review_conversations, 2);
}

#[gpui::test]
async fn test_unresolved_review_conversations_are_counted_on_every_page(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    add_github_repository(&fakes, "octo", "app");
    // 250 conversations: 3 pages. Every third one is resolved.
    let review_conversations = (0..250)
        .map(|index| {
            if index % 3 == 0 {
                FakeReviewConversation::resolved()
            } else {
                FakeReviewConversation::unresolved()
            }
        })
        .collect::<Vec<_>>();
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest {
            body: "The description".into(),
            review_conversations,
            ..FakePullRequest::open(12, "octo", "app", "feature", "tip")
        },
    );
    let store = start_store(&fakes, cx);
    let (_fs, _project, repository) = open_project(
        Some("feature"),
        "tip",
        &[("origin", "https://github.com/octo/app.git")],
        cx,
    )
    .await;

    let pull_request = status(&store, &repository, cx)
        .pull_request()
        .cloned()
        .expect("the pull request should be found");
    assert_eq!(pull_request.body, "The description");
    assert_eq!(pull_request.unresolved_review_conversations, 166);
    let page_requests = fakes
        .github
        .requests()
        .into_iter()
        .filter_map(|request| request.variables?.get("after").cloned())
        .collect::<Vec<_>>();
    assert_eq!(page_requests, vec![json!("100"), json!("200")]);

    // Resolving conversations shows up on the next refresh.
    fakes
        .github
        .update_pull_request("github.com", "octo", "app", 12, |pull_request| {
            for conversation in &mut pull_request.review_conversations {
                conversation.is_resolved = true;
            }
            pull_request.review_conversations[249].is_resolved = false;
        });
    cx.executor().advance_clock(Duration::from_secs(2 * 60));
    cx.run_until_parked();
    let pull_request = status(&store, &repository, cx)
        .pull_request()
        .cloned()
        .expect("the pull request should still be found");
    assert_eq!(pull_request.unresolved_review_conversations, 1);
}

#[gpui::test]
async fn test_viewing_a_pull_request_follows_it_until_the_view_is_released(
    cx: &mut TestAppContext,
) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    add_github_repository(&fakes, "octo", "app");
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest {
            body: "First".into(),
            review_conversations: vec![FakeReviewConversation::unresolved()],
            ..FakePullRequest::open(12, "octo", "app", "feature", "tip")
        },
    );
    let store = start_store(&fakes, cx);
    let key = PullRequestKey {
        repository: GitHubRepository::new("github.com", "octo", "app"),
        number: 12,
    };
    assert_eq!(
        store.read_with(cx, |store, _| store.pull_request(&key)),
        None
    );

    let view = cx.new(|_| ());
    store.update(cx, |store, cx| {
        store.view_pull_request(key.clone(), &view, cx)
    });
    cx.run_until_parked();
    let pull_request = store
        .read_with(cx, |store, _| store.pull_request(&key))
        .expect("viewing should read the pull request");
    assert_eq!(pull_request.body, "First");
    assert_eq!(pull_request.unresolved_review_conversations, 1);
    let requests = pull_request_reads(fakes.github.take_requests());
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].variables,
        Some(json!({ "owner": "octo", "name": "app", "number": 12 }))
    );

    fakes
        .github
        .update_pull_request("github.com", "octo", "app", 12, |pull_request| {
            pull_request.body = "Second".into();
            pull_request.review_conversations[0].is_resolved = true;
        });
    cx.executor().advance_clock(Duration::from_secs(2 * 60));
    cx.run_until_parked();
    let pull_request = store
        .read_with(cx, |store, _| store.pull_request(&key))
        .expect("the pull request should still be followed");
    assert_eq!(pull_request.body, "Second");
    assert_eq!(pull_request.unresolved_review_conversations, 0);
    assert_eq!(pull_request_reads(fakes.github.take_requests()).len(), 1);

    // Released entities are dropped when effects flush, at the end of an update.
    cx.update(|_| drop(view));
    cx.run_until_parked();
    assert_eq!(
        store.read_with(cx, |store, _| store.pull_request(&key)),
        None
    );
    cx.executor().advance_clock(Duration::from_secs(10 * 60));
    cx.run_until_parked();
    assert_eq!(fakes.github.take_requests().len(), 0);
}

#[gpui::test]
async fn test_viewed_pull_request_is_as_fresh_as_its_branch(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    add_github_repository(&fakes, "octo", "app");
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest::open(12, "octo", "app", "feature", "tip"),
    );
    let store = start_store(&fakes, cx);
    let (_fs, _project, repository) = open_project(
        Some("feature"),
        "tip",
        &[("origin", "https://github.com/octo/app.git")],
        cx,
    )
    .await;
    let key = status(&store, &repository, cx)
        .pull_request()
        .expect("the pull request should be found")
        .key
        .clone();
    assert_eq!(
        store
            .read_with(cx, |store, _| store.pull_request(&key))
            .map(|pull_request| pull_request.title),
        Some("Pull request 12".into())
    );

    let view = cx.new(|_| ());
    store.update(cx, |store, cx| {
        store.view_pull_request(key.clone(), &view, cx)
    });
    cx.run_until_parked();

    fakes
        .github
        .update_pull_request("github.com", "octo", "app", 12, |pull_request| {
            pull_request.title = "Renamed".into();
        });
    store.update(cx, |store, cx| store.repository_pushed(&repository, cx));
    cx.run_until_parked();
    assert_eq!(
        store
            .read_with(cx, |store, _| store.pull_request(&key))
            .map(|pull_request| pull_request.title),
        Some("Renamed".into())
    );
    drop(view);
}

#[gpui::test]
async fn test_no_lookup_without_a_github_remote(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    let store = start_store(&fakes, cx);
    let (_fs, _project, repository) = open_project(
        Some("feature"),
        "tip",
        &[("origin", "https://gitlab.com/octo/app.git")],
        cx,
    )
    .await;

    assert_eq!(describe_status(&store, &repository, cx), "not applicable");
    assert_eq!(fakes.github.requests(), Vec::new());
}

#[gpui::test]
async fn test_no_lookup_without_a_token(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    let store = start_store(&fakes, cx);
    let (_fs, _project, repository) = open_project(
        Some("feature"),
        "tip",
        &[("origin", "https://github.com/octo/app.git")],
        cx,
    )
    .await;

    assert_eq!(
        describe_status(&store, &repository, cx),
        "missing token for github.com"
    );
    assert_eq!(fakes.gh.calls(), vec!["github.com".to_string()]);
    assert_eq!(fakes.github.requests(), Vec::new());
}

#[gpui::test]
async fn test_no_lookup_on_the_default_branch_or_detached_head(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    add_github_repository(&fakes, "octo", "app");
    let store = start_store(&fakes, cx);
    let (fs, _project, repository) = open_project(
        Some("main"),
        "tip",
        &[("origin", "https://github.com/octo/app.git")],
        cx,
    )
    .await;
    assert_eq!(describe_status(&store, &repository, cx), "not applicable");

    fs.with_git_state(DOT_GIT.as_ref(), true, |state| {
        state.current_branch_name = None;
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(describe_status(&store, &repository, cx), "not applicable");
    assert_eq!(fakes.github.requests(), Vec::new());
}

#[gpui::test]
async fn test_setting_turns_lookups_off_and_on(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    add_github_repository(&fakes, "octo", "app");
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest::open(12, "octo", "app", "feature", "tip"),
    );
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.git.get_or_insert_default().github_integration = Some(false);
            })
        })
    });
    let store = start_store(&fakes, cx);
    let (_fs, _project, repository) = open_project(
        Some("feature"),
        "tip",
        &[("origin", "https://github.com/octo/app.git")],
        cx,
    )
    .await;
    assert_eq!(describe_status(&store, &repository, cx), "not applicable");
    assert_eq!(fakes.github.requests(), Vec::new());
    assert_eq!(fakes.gh.calls(), Vec::<String>::new());

    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.git.get_or_insert_default().github_integration = Some(true);
            })
        })
    });
    cx.run_until_parked();
    assert_eq!(
        describe_status(&store, &repository, cx),
        "octo/app#12 Open, Mergeable"
    );

    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.git.get_or_insert_default().github_integration = Some(false);
            })
        })
    });
    cx.run_until_parked();
    assert_eq!(describe_status(&store, &repository, cx), "not applicable");
    fakes.github.take_requests();
    cx.executor().advance_clock(Duration::from_secs(10 * 60));
    cx.run_until_parked();
    assert_eq!(fakes.github.requests(), Vec::new());
}

/// Opens a project on a GitHub branch and returns the `Authorization` header
/// of the lookup, with the project, which must stay open for later lookups.
async fn authorization_used(
    fakes: &FakeGitHubDependencies,
    cx: &mut TestAppContext,
) -> (Option<String>, Entity<Project>) {
    add_github_repository(fakes, "octo", "app");
    let _store = start_store(fakes, cx);
    let (_fs, project, _repository) = open_project(
        Some("feature"),
        "tip",
        &[("origin", "https://github.com/octo/app.git")],
        cx,
    )
    .await;
    let requests = fakes.github.requests();
    assert_eq!(requests.len(), 1);
    (requests[0].authorization.clone(), project)
}

#[gpui::test]
async fn test_saved_token_comes_first(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.save_token("github.com", "saved-token");
    fakes.env.set("GH_TOKEN", "gh-token-env");
    fakes.env.set("GITHUB_TOKEN", "github-token-env");
    fakes.gh.set_token("github.com", "gh-cli-token");

    assert_eq!(
        authorization_used(&fakes, cx).await.0.as_deref(),
        Some("Bearer saved-token")
    );
    assert_eq!(fakes.gh.calls(), Vec::<String>::new());
}

#[gpui::test]
async fn test_gh_token_env_comes_before_github_token_env(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "gh-token-env");
    fakes.env.set("GITHUB_TOKEN", "github-token-env");
    fakes.gh.set_token("github.com", "gh-cli-token");

    assert_eq!(
        authorization_used(&fakes, cx).await.0.as_deref(),
        Some("Bearer gh-token-env")
    );
    assert_eq!(fakes.gh.calls(), Vec::<String>::new());
}

#[gpui::test]
async fn test_github_token_env_comes_before_gh(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "");
    fakes.env.set("GITHUB_TOKEN", "github-token-env");
    fakes.gh.set_token("github.com", "gh-cli-token");

    assert_eq!(
        authorization_used(&fakes, cx).await.0.as_deref(),
        Some("Bearer github-token-env")
    );
    assert_eq!(fakes.gh.calls(), Vec::<String>::new());
}

#[gpui::test]
async fn test_gh_token_is_the_last_resort_and_is_cached(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.gh.set_token("github.com", "gh-cli-token");
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest::open(12, "octo", "app", "feature", "tip"),
    );

    let (authorization, _project) = authorization_used(&fakes, cx).await;
    assert_eq!(authorization.as_deref(), Some("Bearer gh-cli-token"));
    assert_eq!(fakes.gh.calls(), vec!["github.com".to_string()]);

    // The open pull request refreshes after two minutes, within the cache's lifetime.
    cx.executor().advance_clock(Duration::from_secs(2 * 60));
    cx.run_until_parked();
    assert_eq!(fakes.github.requests().len(), 2);
    assert_eq!(fakes.gh.calls(), vec!["github.com".to_string()]);
}

#[gpui::test]
async fn test_gh_that_hangs_times_out(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.gh.hang();
    let store = start_store(&fakes, cx);
    let (_fs, _project, repository) = open_project(
        Some("feature"),
        "tip",
        &[("origin", "https://github.com/octo/app.git")],
        cx,
    )
    .await;
    assert_eq!(describe_status(&store, &repository, cx), "loading");

    cx.executor().advance_clock(Duration::from_secs(10));
    cx.run_until_parked();
    assert_eq!(
        describe_status(&store, &repository, cx),
        "missing token for github.com"
    );
}

fn add_enterprise_pull_request(fakes: &FakeGitHubDependencies, host: &str) {
    fakes.github.add_repository(
        host,
        "corp",
        "app",
        FakeRepository {
            default_branch: "main".into(),
            parent: None,
        },
    );
    fakes.github.add_pull_request(
        host,
        "corp",
        "app",
        FakePullRequest::open(5, "corp", "app", "feature", "tip"),
    );
}

#[gpui::test]
async fn test_enterprise_env_tokens_go_only_to_the_gh_host(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "public-token");
    fakes.env.set("GITHUB_TOKEN", "public-token");
    fakes.env.set("GITHUB_ENTERPRISE_TOKEN", "enterprise-token");
    add_enterprise_pull_request(&fakes, "github.example.com");
    let store = start_store(&fakes, cx);
    let (_fs, _project, repository) = open_project(
        Some("feature"),
        "tip",
        &[("origin", "https://github.example.com/corp/app.git")],
        cx,
    )
    .await;

    // The host is GitHub only by its name, so no token from the environment goes to it.
    assert_eq!(
        describe_status(&store, &repository, cx),
        "missing token for github.example.com"
    );
    assert_eq!(fakes.github.requests(), Vec::new());
    assert_eq!(fakes.gh.calls(), vec!["github.example.com".to_string()]);

    fakes.env.set("GH_HOST", "GitHub.Example.com");
    cx.update(|cx| store.update(cx, |store, cx| store.window_activated(cx)));
    cx.run_until_parked();
    assert_eq!(
        describe_status(&store, &repository, cx),
        "corp/app#5 Open, Mergeable"
    );
    let requests = fakes.github.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url, "https://github.example.com/api/graphql");
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer enterprise-token")
    );
}

#[gpui::test]
async fn test_host_named_like_github_gets_no_env_token(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "public-token");
    fakes.env.set("GITHUB_TOKEN", "public-token");
    fakes.env.set("GH_ENTERPRISE_TOKEN", "enterprise-token");
    fakes.env.set("GITHUB_ENTERPRISE_TOKEN", "enterprise-token");
    fakes.env.set("GH_HOST", "github.corp.example");
    add_enterprise_pull_request(&fakes, "github.evil.io");
    let store = start_store(&fakes, cx);
    let (_fs, _project, repository) = open_project(
        Some("feature"),
        "tip",
        &[("origin", "https://github.evil.io/corp/app.git")],
        cx,
    )
    .await;
    assert_eq!(
        describe_status(&store, &repository, cx),
        "missing token for github.evil.io"
    );
    assert_eq!(fakes.github.requests(), Vec::new());

    // A token saved for the host, or one from `gh`, still shows its badges.
    fakes.gh.set_token("github.evil.io", "gh-cli-token");
    cx.executor().advance_clock(Duration::from_secs(10 * 60));
    cx.update(|cx| store.update(cx, |store, cx| store.window_activated(cx)));
    cx.run_until_parked();
    assert_eq!(
        describe_status(&store, &repository, cx),
        "corp/app#5 Open, Mergeable"
    );
    let authorizations = fakes
        .github
        .requests()
        .into_iter()
        .map(|request| request.authorization)
        .collect::<Vec<_>>();
    assert_eq!(
        authorizations,
        vec![Some("Bearer gh-cli-token".to_string())]
    );
}

#[gpui::test]
async fn test_ghe_com_hosts_take_enterprise_env_tokens(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_ENTERPRISE_TOKEN", "enterprise-token");
    add_enterprise_pull_request(&fakes, "octo.ghe.com");
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(
                    r#"{
                        "git_hosting_providers": [
                            { "provider": "github", "base_url": "https://octo.ghe.com", "name": "Octo" }
                        ]
                    }"#,
                    cx,
                )
                .unwrap();
        })
    });
    let store = start_store(&fakes, cx);
    let (_fs, _project, repository) = open_project(
        Some("feature"),
        "tip",
        &[("origin", "https://octo.ghe.com/corp/app.git")],
        cx,
    )
    .await;
    assert_eq!(
        describe_status(&store, &repository, cx),
        "corp/app#5 Open, Mergeable"
    );
    let requests = fakes.github.requests();
    assert_eq!(requests[0].url, "https://api.octo.ghe.com/graphql");
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer enterprise-token")
    );
}

#[gpui::test]
async fn test_github_hosts_from_settings(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "public-token");
    fakes.env.set("GH_ENTERPRISE_TOKEN", "enterprise-token");
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(
                    r#"{
                        "git_hosting_providers": [
                            { "provider": "github", "base_url": "https://octo.ghe.com", "name": "Octo" },
                            { "provider": "github", "base_url": "https://code.corp.net", "name": "Corp" }
                        ]
                    }"#,
                    cx,
                )
                .unwrap();
        })
    });
    let store = start_store(&fakes, cx);

    let (_fs, _project, cloud_repository) = open_project(
        Some("feature"),
        "tip",
        &[("origin", "https://octo.ghe.com/team/app.git")],
        cx,
    )
    .await;
    assert_eq!(
        describe_status(&store, &cloud_repository, cx),
        "no pull request"
    );
    let requests = fakes.github.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url, "https://api.octo.ghe.com/graphql");
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer public-token")
    );

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/server"), json!({ ".git": {} }))
        .await;
    fs.with_git_state(path!("/server/.git").as_ref(), true, |state| {
        state.branches.insert("feature".into());
        state.current_branch_name = Some("feature".into());
        state
            .remotes
            .insert("origin".into(), "git@code.corp.net:team/app.git".into());
    })
    .unwrap();
    let _project = Project::test(fs, [path!("/server").as_ref()], cx).await;
    cx.run_until_parked();
    let requests = fakes.github.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url, "https://code.corp.net/api/graphql");
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer enterprise-token")
    );
}

#[gpui::test]
async fn test_old_closed_pull_request_without_the_tip_is_not_shown(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    add_github_repository(&fakes, "octo", "app");
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest::open(3, "octo", "app", "feature", "old-head").with_state("CLOSED"),
    );
    let store = start_store(&fakes, cx);
    let (_fs, _project, repository) = open_project(
        Some("feature"),
        "new-tip",
        &[("origin", "https://github.com/octo/app.git")],
        cx,
    )
    .await;

    assert_eq!(describe_status(&store, &repository, cx), "no pull request");
    let requests = fakes.github.take_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].method, "GET");
    assert_eq!(
        requests[1].url,
        "https://api.github.com/repos/octo/app/compare/old-head...new-tip?per_page=1"
    );

    // The comparison is cached by pull request and commit.
    cx.update(|cx| store.update(cx, |store, cx| store.repository_pushed(&repository, cx)));
    cx.run_until_parked();
    let requests = fakes.github.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url, "https://api.github.com/graphql");
}

#[gpui::test]
async fn test_merged_pull_request_stays_until_new_work(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    add_github_repository(&fakes, "octo", "app");
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest::open(4, "octo", "app", "feature", "head").with_state("MERGED"),
    );
    fakes
        .github
        .set_comparison("github.com", "octo", "app", "head", "older", "behind");
    fakes
        .github
        .set_comparison("github.com", "octo", "app", "head", "newer", "ahead");
    let store = start_store(&fakes, cx);
    let (fs, _project, repository) = open_project(
        Some("feature"),
        "head",
        &[("origin", "https://github.com/octo/app.git")],
        cx,
    )
    .await;
    assert_eq!(
        describe_status(&store, &repository, cx),
        "octo/app#4 Merged, Mergeable"
    );

    // Resetting to an ancestor of the pull request's head is no new work.
    fs.with_git_state(DOT_GIT.as_ref(), true, |state| {
        state.refs.insert("HEAD".into(), "older".into());
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(
        describe_status(&store, &repository, cx),
        "octo/app#4 Merged, Mergeable"
    );

    fs.with_git_state(DOT_GIT.as_ref(), true, |state| {
        state.refs.insert("HEAD".into(), "newer".into());
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(describe_status(&store, &repository, cx), "no pull request");

    // Then a new pull request for the same branch is found.
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest::open(9, "octo", "app", "feature", "newer"),
    );
    cx.update(|cx| store.update(cx, |store, cx| store.repository_pushed(&repository, cx)));
    cx.run_until_parked();
    assert_eq!(
        describe_status(&store, &repository, cx),
        "octo/app#9 Open, Mergeable"
    );
}

#[gpui::test]
async fn test_fork_branch_finds_its_pull_request_in_the_parent(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    fakes.github.add_repository(
        "github.com",
        "me",
        "app",
        FakeRepository {
            default_branch: "main".into(),
            parent: Some(("octo".into(), "app".into())),
        },
    );
    add_github_repository(&fakes, "octo", "app");
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest::open(7, "me", "app", "feature", "tip"),
    );
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest::open(8, "someone", "app", "feature", "other"),
    );
    let store = start_store(&fakes, cx);
    let (_fs, _project, repository) = open_project(
        Some("feature"),
        "tip",
        &[
            ("origin", "https://github.com/me/app.git"),
            ("upstream", "https://github.com/octo/app.git"),
        ],
        cx,
    )
    .await;

    assert_eq!(
        describe_status(&store, &repository, cx),
        "octo/app#7 Open, Mergeable"
    );
    let requests = fakes.github.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].variables,
        Some(json!({ "owner": "me", "name": "app", "head": "feature" }))
    );
}

#[gpui::test]
async fn test_same_named_branch_from_another_owner_never_matches(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    fakes.github.add_repository(
        "github.com",
        "me",
        "app",
        FakeRepository {
            default_branch: "main".into(),
            parent: Some(("octo".into(), "app".into())),
        },
    );
    add_github_repository(&fakes, "octo", "app");
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest::open(8, "someone", "app", "feature", "tip"),
    );
    let store = start_store(&fakes, cx);
    let (_fs, _project, repository) = open_project(
        Some("feature"),
        "tip",
        &[("origin", "https://github.com/me/app.git")],
        cx,
    )
    .await;

    assert_eq!(describe_status(&store, &repository, cx), "no pull request");
}

#[gpui::test]
async fn test_own_repository_comes_before_the_fork_parent(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    fakes.github.add_repository(
        "github.com",
        "me",
        "app",
        FakeRepository {
            default_branch: "main".into(),
            parent: Some(("octo".into(), "app".into())),
        },
    );
    add_github_repository(&fakes, "octo", "app");
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest::open(7, "me", "app", "feature", "tip"),
    );
    fakes.github.add_pull_request(
        "github.com",
        "me",
        "app",
        FakePullRequest::open(2, "me", "app", "feature", "tip"),
    );
    let store = start_store(&fakes, cx);
    let (_fs, _project, repository) = open_project(
        Some("feature"),
        "tip",
        &[("origin", "https://github.com/me/app.git")],
        cx,
    )
    .await;

    assert_eq!(
        describe_status(&store, &repository, cx),
        "me/app#2 Open, Mergeable"
    );
}

#[gpui::test]
async fn test_push_remote_comes_from_the_upstream_ref(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    fakes.github.add_repository(
        "github.com",
        "team",
        "app",
        FakeRepository {
            default_branch: "main".into(),
            parent: None,
        },
    );
    fakes.github.add_pull_request(
        "github.com",
        "team",
        "app",
        FakePullRequest::open(3, "team", "app", "remote-name", "tip"),
    );
    let store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/project"), json!({ ".git": {} }))
        .await;
    fs.with_git_state(DOT_GIT.as_ref(), true, |state| {
        state.branches.insert("local".into());
        state.current_branch_name = Some("local".into());
        state.branch_upstreams.insert(
            "local".into(),
            tracked_upstream("refs/remotes/team/fork/remote-name"),
        );
        state
            .remotes
            .insert("origin".into(), "https://github.com/octo/app.git".into());
        state
            .remotes
            .insert("team".into(), "https://github.com/other/app.git".into());
        state
            .remotes
            .insert("team/fork".into(), "https://github.com/team/app.git".into());
    })
    .unwrap();
    let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
    cx.run_until_parked();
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

    assert_eq!(
        describe_status(&store, &repository, cx),
        "team/app#3 Open, Mergeable"
    );
    assert_eq!(
        fakes.github.requests()[0].variables,
        Some(json!({ "owner": "team", "name": "app", "head": "remote-name" }))
    );
}

#[gpui::test]
async fn test_push_remote_without_an_upstream(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    let _store = start_store(&fakes, cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/project"), json!({ ".git": {} }))
        .await;
    fs.with_git_state(DOT_GIT.as_ref(), true, |state| {
        state.branches.insert("feature".into());
        state.current_branch_name = Some("feature".into());
        state.push_remotes.insert("feature".into(), "fork".into());
        state
            .remotes
            .insert("origin".into(), "https://github.com/octo/app.git".into());
        state
            .remotes
            .insert("fork".into(), "https://github.com/me/app.git".into());
    })
    .unwrap();
    let _project = Project::test(fs.clone(), [path!("/project").as_ref()], cx).await;
    cx.run_until_parked();
    assert_eq!(
        fakes.github.take_requests()[0].variables,
        Some(json!({ "owner": "me", "name": "app", "head": "feature" }))
    );

    // With no push remote configured, the branch goes to `origin`.
    fs.with_git_state(DOT_GIT.as_ref(), true, |state| {
        state.push_remotes.clear();
        state.branches.insert("other".into());
        state.current_branch_name = Some("other".into());
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(
        fakes.github.take_requests()[0].variables,
        Some(json!({ "owner": "octo", "name": "app", "head": "other" }))
    );
}

#[gpui::test]
async fn test_focus_refreshes_at_most_once_a_minute(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    add_github_repository(&fakes, "octo", "app");
    let store = start_store(&fakes, cx);
    let (_fs, _project, repository) = open_project(
        Some("feature"),
        "tip",
        &[("origin", "https://github.com/octo/app.git")],
        cx,
    )
    .await;
    assert_eq!(describe_status(&store, &repository, cx), "no pull request");
    assert_eq!(fakes.github.take_requests().len(), 1);

    let focus = |cx: &mut TestAppContext| {
        cx.update(|cx| store.update(cx, |store, cx| store.window_activated(cx)));
        cx.run_until_parked();
    };
    focus(cx);
    assert_eq!(fakes.github.take_requests().len(), 1);

    focus(cx);
    cx.executor().advance_clock(Duration::from_secs(59));
    focus(cx);
    assert_eq!(fakes.github.take_requests().len(), 0);

    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest::open(12, "octo", "app", "feature", "tip"),
    );
    cx.executor().advance_clock(Duration::from_secs(1));
    focus(cx);
    assert_eq!(fakes.github.take_requests().len(), 1);
    assert_eq!(
        describe_status(&store, &repository, cx),
        "octo/app#12 Open, Mergeable"
    );
}

#[gpui::test]
async fn test_push_from_zed_looks_up_right_away(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    add_github_repository(&fakes, "octo", "app");
    let store = start_store(&fakes, cx);
    let (_fs, _project, repository) = open_project(
        Some("feature"),
        "tip",
        &[("origin", "https://github.com/octo/app.git")],
        cx,
    )
    .await;
    assert_eq!(describe_status(&store, &repository, cx), "no pull request");

    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest::open(12, "octo", "app", "feature", "tip"),
    );
    cx.update(|cx| store.update(cx, |store, cx| store.repository_pushed(&repository, cx)));
    cx.run_until_parked();
    assert_eq!(
        describe_status(&store, &repository, cx),
        "octo/app#12 Open, Mergeable"
    );
}

#[gpui::test]
async fn test_open_pull_request_refreshes_every_two_minutes(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    add_github_repository(&fakes, "octo", "app");
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest::open(12, "octo", "app", "feature", "tip"),
    );
    let store = start_store(&fakes, cx);
    let (_fs, _project, repository) = open_project(
        Some("feature"),
        "tip",
        &[("origin", "https://github.com/octo/app.git")],
        cx,
    )
    .await;
    assert_eq!(fakes.github.take_requests().len(), 1);

    cx.executor().advance_clock(Duration::from_secs(119));
    cx.run_until_parked();
    assert_eq!(fakes.github.take_requests().len(), 0);

    fakes
        .github
        .set_pull_request_state("github.com", "octo", "app", 12, "MERGED");
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(fakes.github.take_requests().len(), 1);
    assert_eq!(
        describe_status(&store, &repository, cx),
        "octo/app#12 Merged, Mergeable"
    );

    // A pull request that is no longer open isn't polled.
    cx.executor().advance_clock(Duration::from_secs(10 * 60));
    cx.run_until_parked();
    assert_eq!(fakes.github.take_requests().len(), 0);
}

#[gpui::test]
async fn test_rate_limits_are_waited_out(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    add_github_repository(&fakes, "octo", "app");
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest::open(12, "octo", "app", "feature", "tip"),
    );
    fakes.github.rate_limit_next_request(30);
    let store = start_store(&fakes, cx);
    let (_fs, _project, repository) = open_project(
        Some("feature"),
        "tip",
        &[("origin", "https://github.com/octo/app.git")],
        cx,
    )
    .await;
    assert_eq!(describe_status(&store, &repository, cx), "loading");
    assert_eq!(fakes.github.take_requests().len(), 1);

    cx.executor().advance_clock(Duration::from_secs(29));
    cx.run_until_parked();
    assert_eq!(fakes.github.take_requests().len(), 0);

    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(fakes.github.take_requests().len(), 1);
    assert_eq!(
        describe_status(&store, &repository, cx),
        "octo/app#12 Open, Mergeable"
    );
}

#[gpui::test]
async fn test_switching_branches_shows_the_new_branch_pull_request(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    add_github_repository(&fakes, "octo", "app");
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest::open(12, "octo", "app", "feature", "tip"),
    );
    let store = start_store(&fakes, cx);
    let (fs, _project, repository) = open_project(
        Some("feature"),
        "tip",
        &[("origin", "https://github.com/octo/app.git")],
        cx,
    )
    .await;
    assert_eq!(
        describe_status(&store, &repository, cx),
        "octo/app#12 Open, Mergeable"
    );

    fs.with_git_state(DOT_GIT.as_ref(), true, |state| {
        state.branches.insert("other".into());
        state.current_branch_name = Some("other".into());
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(describe_status(&store, &repository, cx), "no pull request");
}

async fn sign_in(
    store: &Entity<PullRequestStore>,
    host: &str,
    token: &str,
    cx: &mut TestAppContext,
) -> anyhow::Result<()> {
    let task = store.update(cx, |store, cx| store.sign_in(host, token, cx));
    let result = task.await;
    cx.run_until_parked();
    result
}

async fn sign_out(
    store: &Entity<PullRequestStore>,
    host: &str,
    cx: &mut TestAppContext,
) -> anyhow::Result<()> {
    let task = store.update(cx, |store, cx| store.sign_out(host, cx));
    let result = task.await;
    cx.run_until_parked();
    result
}

#[gpui::test]
async fn test_signing_in_shows_the_pull_request_without_a_restart(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    add_github_repository(&fakes, "octo", "app");
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest::open(12, "octo", "app", "feature", "tip"),
    );
    let store = start_store(&fakes, cx);
    let (_fs, _project, repository) = open_project(
        Some("feature"),
        "tip",
        &[("origin", "https://github.com/octo/app.git")],
        cx,
    )
    .await;
    assert_eq!(
        describe_status(&store, &repository, cx),
        "missing token for github.com"
    );

    sign_in(&store, " https://GitHub.com/ ", " saved-token\n", cx)
        .await
        .unwrap();
    assert_eq!(
        describe_status(&store, &repository, cx),
        "octo/app#12 Open, Mergeable"
    );
    let requests = fakes.github.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer saved-token")
    );
    assert_eq!(
        fakes
            .credentials
            .state
            .lock()
            .keys
            .get("https://github.com/zed-github-token")
            .cloned(),
        Some(b"saved-token".to_vec())
    );
}

#[gpui::test]
async fn test_signing_in_replaces_a_token_already_in_use(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    let (authorization, _project) = authorization_used(&fakes, cx).await;
    assert_eq!(authorization.as_deref(), Some("Bearer env-token"));
    let store = cx.update(|cx| PullRequestStore::global(cx)).unwrap();

    sign_in(&store, "github.com", "saved-token", cx)
        .await
        .unwrap();
    let requests = fakes.github.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1].authorization.as_deref(),
        Some("Bearer saved-token")
    );
}

#[gpui::test]
async fn test_signing_out_falls_back_to_env_then_gh(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.save_token("github.com", "saved-token");
    fakes.env.set("GH_TOKEN", "env-token");
    fakes.gh.set_token("github.com", "gh-cli-token");
    let (authorization, _project) = authorization_used(&fakes, cx).await;
    assert_eq!(authorization.as_deref(), Some("Bearer saved-token"));
    let store = cx.update(|cx| PullRequestStore::global(cx)).unwrap();
    fakes.github.take_requests();

    sign_out(&store, "github.com", cx).await.unwrap();
    assert_eq!(
        fakes.credentials.state.lock().keys.len(),
        0,
        "signing out deletes the saved token"
    );
    let requests = fakes.github.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer env-token")
    );

    fakes.env.remove("GH_TOKEN");
    sign_in(&store, "github.com", "saved-token", cx)
        .await
        .unwrap();
    sign_out(&store, "github.com", cx).await.unwrap();
    let requests = fakes.github.requests();
    assert_eq!(
        requests
            .last()
            .and_then(|request| request.authorization.as_deref()),
        Some("Bearer gh-cli-token")
    );
}

#[gpui::test]
async fn test_signing_out_without_another_token_shows_the_missing_token(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.save_token("github.com", "saved-token");
    add_github_repository(&fakes, "octo", "app");
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest::open(12, "octo", "app", "feature", "tip"),
    );
    let store = start_store(&fakes, cx);
    let (_fs, _project, repository) = open_project(
        Some("feature"),
        "tip",
        &[("origin", "https://github.com/octo/app.git")],
        cx,
    )
    .await;
    assert_eq!(
        describe_status(&store, &repository, cx),
        "octo/app#12 Open, Mergeable"
    );

    sign_out(&store, "github.com", cx).await.unwrap();
    assert_eq!(
        describe_status(&store, &repository, cx),
        "missing token for github.com"
    );
}

#[gpui::test]
async fn test_saved_token_is_used_only_for_its_host(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.save_token("github.example.com", "enterprise-saved-token");
    fakes.env.set("GH_TOKEN", "env-token");
    fakes.gh.set_token("github.com", "gh-cli-token");

    assert_eq!(
        authorization_used(&fakes, cx).await.0.as_deref(),
        Some("Bearer env-token")
    );
}

#[gpui::test]
async fn test_saved_token_comes_before_enterprise_env_tokens(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_ENTERPRISE_TOKEN", "enterprise-env-token");
    fakes.env.set("GH_HOST", "github.example.com");
    fakes.github.add_repository(
        "github.example.com",
        "corp",
        "app",
        FakeRepository {
            default_branch: "main".into(),
            parent: None,
        },
    );
    let store = start_store(&fakes, cx);
    let (_fs, _project, _repository) = open_project(
        Some("feature"),
        "tip",
        &[("origin", "https://github.example.com/corp/app.git")],
        cx,
    )
    .await;
    sign_in(&store, "github.example.com", "enterprise-saved-token", cx)
        .await
        .unwrap();

    let requests = fakes.github.requests();
    assert_eq!(
        requests
            .iter()
            .map(|request| request.authorization.as_deref().unwrap_or_default())
            .collect::<Vec<_>>(),
        vec![
            "Bearer enterprise-env-token",
            "Bearer enterprise-saved-token"
        ]
    );
}

#[gpui::test]
async fn test_keychain_error_when_signing_in_is_returned(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.credentials.state.lock().fail_writes = true;
    let store = start_store(&fakes, cx);
    let (_fs, _project, repository) = open_project(
        Some("feature"),
        "tip",
        &[("origin", "https://github.com/octo/app.git")],
        cx,
    )
    .await;

    let error = sign_in(&store, "github.com", "saved-token", cx)
        .await
        .expect_err("saving the token should fail");
    assert!(
        format!("{error:#}").contains("keyring unavailable"),
        "unexpected error: {error:#}"
    );
    assert_eq!(
        describe_status(&store, &repository, cx),
        "missing token for github.com"
    );
    assert_eq!(fakes.github.requests(), Vec::new());

    let error = sign_out(&store, "github.com", cx)
        .await
        .expect_err("deleting the token should fail");
    assert!(
        format!("{error:#}").contains("keyring unavailable"),
        "unexpected error: {error:#}"
    );
}

#[gpui::test]
async fn test_unreadable_keychain_falls_back_to_env(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.credentials.state.lock().fail_reads = true;
    fakes.env.set("GH_TOKEN", "env-token");

    assert_eq!(
        authorization_used(&fakes, cx).await.0.as_deref(),
        Some("Bearer env-token")
    );
}

#[gpui::test]
async fn test_signing_in_rejects_an_empty_host_or_token(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    let store = start_store(&fakes, cx);

    assert!(sign_in(&store, "github.com", "  ", cx).await.is_err());
    assert!(sign_in(&store, " ", "token", cx).await.is_err());
    assert!(sign_in(&store, "not a host", "token", cx).await.is_err());
    assert_eq!(fakes.credentials.state.lock().keys.len(), 0);
}

fn offers_create_pull_request(
    store: &Entity<PullRequestStore>,
    repository: &Entity<Repository>,
    cx: &mut TestAppContext,
) -> bool {
    store.read_with(cx, |store, cx| {
        store.offers_create_pull_request(repository, cx)
    })
}

#[gpui::test]
async fn test_create_pull_request_is_offered_for_a_branch_without_one(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    add_github_repository(&fakes, "octo", "app");
    let store = start_store(&fakes, cx);
    let (fs, _project, repository) = open_project(
        Some("feature"),
        "tip",
        &[("origin", "https://github.com/octo/app.git")],
        cx,
    )
    .await;
    assert!(offers_create_pull_request(&store, &repository, cx));

    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest::open(12, "octo", "app", "feature", "tip"),
    );
    cx.update(|cx| store.update(cx, |store, cx| store.repository_pushed(&repository, cx)));
    cx.run_until_parked();
    assert!(!offers_create_pull_request(&store, &repository, cx));

    fs.with_git_state(DOT_GIT.as_ref(), true, |state| {
        state.branches.insert("main".into());
        state.current_branch_name = Some("main".into());
    })
    .unwrap();
    cx.run_until_parked();
    assert!(!offers_create_pull_request(&store, &repository, cx));
}

#[gpui::test]
async fn test_create_pull_request_is_not_offered_without_a_token(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    add_github_repository(&fakes, "octo", "app");
    let store = start_store(&fakes, cx);
    let (_fs, _project, repository) = open_project(
        Some("feature"),
        "tip",
        &[("origin", "https://github.com/octo/app.git")],
        cx,
    )
    .await;
    assert!(!offers_create_pull_request(&store, &repository, cx));
}
