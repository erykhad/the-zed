use std::sync::Arc;

use askpass::AskPassDelegate;
use fs::FakeFs;
use gpui::{Entity, TestAppContext};
use pretty_assertions::assert_eq;
use project::Project;
use project::git_store::Repository;
use serde_json::{Value, json};
use util::path;

use crate::pull_request_store_tests::{
    add_github_repository, init_test, start_store, tracked_upstream,
};
use crate::test_support::{FakeGitHubDependencies, FakePullRequest, FakeRepository};
use crate::{
    CreatePullRequestError, GitHubRepository, NewPullRequest, PullRequest, PullRequestDefaults,
    PullRequestStore, PullRequestTarget,
};

const ROOT: &str = path!("/project");
const DOT_GIT: &str = path!("/project/.git");

/// Adds `erykhad/the-zed` on GitHub as a fork of `zed-industries/zed`.
fn add_fork(fakes: &FakeGitHubDependencies) {
    fakes.github.add_repository(
        "github.com",
        "zed-industries",
        "zed",
        FakeRepository {
            default_branch: "main".into(),
            parent: None,
        },
    );
    fakes.github.add_repository(
        "github.com",
        "erykhad",
        "the-zed",
        FakeRepository {
            default_branch: "main".into(),
            parent: Some(("zed-industries".into(), "zed".into())),
        },
    );
}

/// Opens a project with `feature` checked out and `origin` at `owner/name`.
/// The branch tracks `origin/feature` when `pushed`.
async fn open_project(
    files: Value,
    owner: &str,
    name: &str,
    pushed: bool,
    cx: &mut TestAppContext,
) -> (Arc<FakeFs>, Entity<Project>, Entity<Repository>) {
    let fs = FakeFs::new(cx.executor());
    let mut tree = json!({ ".git": {}, "file.txt": "" });
    if let (Some(tree), Some(files)) = (tree.as_object_mut(), files.as_object()) {
        tree.extend(files.clone());
    }
    fs.insert_tree(ROOT, tree).await;
    fs.with_git_state(DOT_GIT.as_ref(), true, |state| {
        state.branches.insert("feature".into());
        if pushed {
            state.branch_upstreams.insert(
                "feature".into(),
                tracked_upstream("refs/remotes/origin/feature"),
            );
        }
        state.current_branch_name = Some("feature".into());
        state.refs.insert("HEAD".into(), "tip".into());
        state.remotes.insert(
            "origin".into(),
            format!("https://github.com/{owner}/{name}.git"),
        );
    })
    .unwrap();
    let project = Project::test(fs.clone(), [ROOT.as_ref()], cx).await;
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

async fn defaults(
    store: &Entity<PullRequestStore>,
    repository: &Entity<Repository>,
    cx: &mut TestAppContext,
) -> anyhow::Result<PullRequestDefaults> {
    let task = store.update(cx, |store, cx| store.pull_request_defaults(repository, cx));
    task.await
}

async fn create(
    store: &Entity<PullRequestStore>,
    repository: &Entity<Repository>,
    request: NewPullRequest,
    cx: &mut TestAppContext,
) -> Result<PullRequest, CreatePullRequestError> {
    let askpass = AskPassDelegate::new(&mut cx.to_async(), |_, _, _| {});
    let task = store.update(cx, |store, cx| {
        store.create_pull_request(repository, request, askpass, cx)
    });
    let result = task.await;
    cx.run_until_parked();
    result
}

fn new_pull_request(owner: &str, name: &str, head: &str) -> NewPullRequest {
    NewPullRequest {
        target: GitHubRepository::new("github.com", owner, name),
        head: head.to_string().into(),
        base: "main".into(),
        title: "Add the thing".into(),
        body: "It adds the thing.".into(),
        draft: false,
    }
}

/// The bodies of the pull requests created, in order.
fn created(fakes: &FakeGitHubDependencies) -> Vec<(String, Value)> {
    fakes
        .github
        .requests()
        .into_iter()
        .filter(|request| request.method == "POST" && request.url.ends_with("/pulls"))
        .map(|request| (request.url, request.body.unwrap_or_default()))
        .collect()
}

#[gpui::test]
async fn test_defaults_target_the_fork_and_offer_its_parent(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    add_fork(&fakes);
    let store = start_store(&fakes, cx);
    let (_fs, _project, repository) = open_project(json!({}), "erykhad", "the-zed", true, cx).await;

    let defaults = defaults(&store, &repository, cx).await.unwrap();
    assert_eq!(
        defaults,
        PullRequestDefaults {
            branch: "feature".into(),
            needs_push: false,
            targets: vec![
                PullRequestTarget {
                    repository: GitHubRepository::new("github.com", "erykhad", "the-zed"),
                    default_branch: Some("main".into()),
                    branches: vec!["main".into()],
                    head: "feature".into(),
                    is_fork_parent: false,
                },
                PullRequestTarget {
                    repository: GitHubRepository::new("github.com", "zed-industries", "zed"),
                    default_branch: Some("main".into()),
                    branches: vec!["main".into()],
                    head: "erykhad:feature".into(),
                    is_fork_parent: true,
                },
            ],
            template: None,
        }
    );
}

#[gpui::test]
async fn test_defaults_list_each_target_branches_default_first(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    add_fork(&fakes);
    let github = &fakes.github;
    github.add_branch(
        "github.com",
        "erykhad",
        "the-zed",
        "main",
        "2026-01-01T00:00:00Z",
    );
    github.add_branch(
        "github.com",
        "erykhad",
        "the-zed",
        "old",
        "2025-06-01T00:00:00Z",
    );
    github.add_branch(
        "github.com",
        "erykhad",
        "the-zed",
        "newest",
        "2026-03-01T00:00:00Z",
    );
    github.add_branch(
        "github.com",
        "erykhad",
        "the-zed",
        "newer",
        "2026-02-01T00:00:00Z",
    );
    for minute in 0..105 {
        github.add_branch(
            "github.com",
            "zed-industries",
            "zed",
            &format!("parent-{minute:03}"),
            &format!("2026-01-01T{:02}:{:02}:00Z", minute / 60, minute % 60),
        );
    }
    let store = start_store(&fakes, cx);
    let (_fs, _project, repository) = open_project(json!({}), "erykhad", "the-zed", true, cx).await;

    let defaults = defaults(&store, &repository, cx).await.unwrap();
    let branches = |index: usize| -> Vec<String> {
        defaults.targets[index]
            .branches
            .iter()
            .map(ToString::to_string)
            .collect()
    };
    assert_eq!(branches(0), ["main", "newest", "newer", "old"]);

    // The parent's default branch is older than its 100 most recent
    // branches, and still comes first.
    let parent_branches = branches(1);
    assert!(defaults.targets[1].is_fork_parent);
    assert_eq!(parent_branches.len(), 100);
    assert_eq!(parent_branches[..3], ["main", "parent-104", "parent-103"]);
    assert_eq!(
        parent_branches.last().map(String::as_str),
        Some("parent-006")
    );
}

#[gpui::test]
async fn test_defaults_need_a_token(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    add_fork(&fakes);
    let store = start_store(&fakes, cx);
    let (_fs, _project, repository) = open_project(json!({}), "erykhad", "the-zed", true, cx).await;

    let error = defaults(&store, &repository, cx).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "No GitHub token for github.com was found on this computer. Sign in to github.com first."
    );
}

#[gpui::test]
async fn test_template_follows_github_lookup_order(cx: &mut TestAppContext) {
    async fn template(files: Value, cx: &mut TestAppContext) -> Option<String> {
        let fakes = init_test(cx);
        fakes.env.set("GH_TOKEN", "env-token");
        add_github_repository(&fakes, "octo", "app");
        let store = start_store(&fakes, cx);
        let (_fs, _project, repository) = open_project(files, "octo", "app", true, cx).await;
        defaults(&store, &repository, cx).await.unwrap().template
    }

    assert_eq!(
        template(
            json!({
                ".github": { "PULL_REQUEST_TEMPLATE.md": "from .github" },
                "pull_request_template.md": "from the root",
                "docs": { "pull_request_template.md": "from docs" },
            }),
            cx
        )
        .await
        .as_deref(),
        Some("from .github")
    );
    assert_eq!(
        template(
            json!({
                ".github": { "workflows": { "ci.yml": "" } },
                "Pull_Request_Template.md": "from the root",
                "docs": { "pull_request_template.md": "from docs" },
            }),
            cx
        )
        .await
        .as_deref(),
        Some("from the root")
    );
    // A folder of several templates is only offered by GitHub through a URL.
    assert_eq!(
        template(
            json!({
                ".github": {
                    "PULL_REQUEST_TEMPLATE": {
                        "bug.md": "bug",
                        "feature.md": "feature",
                    }
                },
                "docs": { "pull_request_template.md": "from docs" },
            }),
            cx
        )
        .await
        .as_deref(),
        Some("from docs")
    );
    assert_eq!(template(json!({ "README.md": "" }), cx).await, None);
}

#[gpui::test]
async fn test_create_sends_each_choice(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    add_fork(&fakes);
    let store = start_store(&fakes, cx);
    let (_fs, _project, repository) = open_project(json!({}), "erykhad", "the-zed", true, cx).await;

    let pull_request = create(
        &store,
        &repository,
        new_pull_request("erykhad", "the-zed", "feature"),
        cx,
    )
    .await
    .unwrap();
    assert_eq!(
        pull_request.url,
        "https://github.com/erykhad/the-zed/pull/1"
    );

    fakes.github.take_requests();
    let pull_request = create(
        &store,
        &repository,
        NewPullRequest {
            base: "release".into(),
            draft: true,
            ..new_pull_request("zed-industries", "zed", "erykhad:feature")
        },
        cx,
    )
    .await
    .unwrap();
    assert_eq!(
        pull_request.url,
        "https://github.com/zed-industries/zed/pull/1"
    );
    assert_eq!(pull_request.state, crate::PullRequestState::Draft);
    assert_eq!(
        created(&fakes),
        vec![(
            "https://api.github.com/repos/zed-industries/zed/pulls".to_string(),
            json!({
                "title": "Add the thing",
                "body": "It adds the thing.",
                "head": "erykhad:feature",
                "base": "release",
                "draft": true,
            })
        )]
    );
}

#[gpui::test]
async fn test_create_pushes_a_branch_without_upstream_first(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    add_github_repository(&fakes, "octo", "app");
    let store = start_store(&fakes, cx);
    let (fs, _project, repository) = open_project(json!({}), "octo", "app", false, cx).await;
    assert!(defaults(&store, &repository, cx).await.unwrap().needs_push);

    create(
        &store,
        &repository,
        new_pull_request("octo", "app", "feature"),
        cx,
    )
    .await
    .unwrap();

    let pushes = fs
        .with_git_state(DOT_GIT.as_ref(), false, |state| state.pushes.clone())
        .unwrap();
    assert_eq!(pushes, vec!["origin feature:feature"]);
    assert_eq!(created(&fakes).len(), 1);
    assert!(!defaults(&store, &repository, cx).await.unwrap().needs_push);

    // Once pushed, Create doesn't push again.
    fakes
        .github
        .set_pull_request_state("github.com", "octo", "app", 1, "CLOSED");
    create(
        &store,
        &repository,
        new_pull_request("octo", "app", "feature"),
        cx,
    )
    .await
    .unwrap();
    let pushes = fs
        .with_git_state(DOT_GIT.as_ref(), false, |state| state.pushes.len())
        .unwrap();
    assert_eq!(pushes, 1);
}

#[gpui::test]
async fn test_create_errors_are_worded_for_the_dialog(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    add_github_repository(&fakes, "octo", "app");
    add_github_repository(&fakes, "octo", "locked");
    fakes.github.make_read_only("github.com", "octo", "locked");
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest::open(7, "octo", "app", "taken", "tip"),
    );
    let store = start_store(&fakes, cx);
    let (_fs, _project, repository) = open_project(json!({}), "octo", "app", true, cx).await;

    async fn error(
        store: &Entity<PullRequestStore>,
        repository: &Entity<Repository>,
        request: NewPullRequest,
        cx: &mut TestAppContext,
    ) -> CreatePullRequestError {
        create(store, repository, request, cx).await.unwrap_err()
    }

    let missing_title = error(
        &store,
        &repository,
        NewPullRequest {
            title: String::new(),
            ..new_pull_request("octo", "app", "feature")
        },
        cx,
    )
    .await;
    assert_eq!(
        missing_title,
        CreatePullRequestError::Invalid(vec!["The title is missing.".into()])
    );
    assert_eq!(
        missing_title.to_string(),
        "GitHub rejected the pull request: The title is missing."
    );

    assert_eq!(
        error(
            &store,
            &repository,
            new_pull_request("octo", "app", "taken"),
            cx
        )
        .await
        .to_string(),
        "GitHub rejected the pull request: A pull request already exists for octo:taken."
    );
    assert_eq!(
        error(
            &store,
            &repository,
            new_pull_request("octo", "locked", "octo:feature"),
            cx
        )
        .await
        .to_string(),
        "Your token may not create pull requests in octo/locked."
    );
    assert_eq!(
        error(
            &store,
            &repository,
            new_pull_request("octo", "missing", "octo:feature"),
            cx
        )
        .await
        .to_string(),
        "octo/missing wasn't found on github.com, or your token can't see it."
    );

    fakes.env.remove("GH_TOKEN");
    assert_eq!(
        error(
            &store,
            &repository,
            new_pull_request("octo", "app", "feature"),
            cx
        )
        .await,
        CreatePullRequestError::MissingToken("github.com".into())
    );
}
