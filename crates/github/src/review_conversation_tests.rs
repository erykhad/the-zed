use std::time::Duration;

use gpui::{AppContext as _, Entity, TestAppContext};
use pretty_assertions::assert_eq;
use serde_json::json;

use crate::pull_request_store_tests::{add_github_repository, init_test, open_project, start_store};
use crate::test_support::{FakeComment, FakeGitHubDependencies, FakePullRequest, FakeReviewConversation};
use crate::{GitHubRepository, PullRequestDiscussion, PullRequestKey, PullRequestStore};

fn key(number: u64) -> PullRequestKey {
    PullRequestKey {
        repository: GitHubRepository::new("github.com", "octo", "app"),
        number,
    }
}

fn add_pull_request(
    fakes: &FakeGitHubDependencies,
    review_conversations: Vec<FakeReviewConversation>,
    pr_comments: Vec<FakeComment>,
) {
    fakes.github.add_pull_request(
        "github.com",
        "octo",
        "app",
        FakePullRequest {
            review_conversations,
            pr_comments,
            ..FakePullRequest::open(12, "octo", "app", "feature", "tip")
        },
    );
}

/// Opens the pull request in a view, which is kept alive as long as the returned entity.
fn view(store: &Entity<PullRequestStore>, cx: &mut TestAppContext) -> Entity<()> {
    let view = cx.new(|_| ());
    store.update(cx, |store, cx| store.view_pull_request(key(12), &view, cx));
    cx.run_until_parked();
    view
}

fn discussion(store: &Entity<PullRequestStore>, cx: &mut TestAppContext) -> PullRequestDiscussion {
    store
        .read_with(cx, |store, _| store.discussion(&key(12)).cloned())
        .expect("the discussion of a viewed pull request should be read")
}

/// One line per Review Conversation, grouped by file, as the PR tab lists them.
fn describe_by_file(discussion: &PullRequestDiscussion) -> Vec<String> {
    discussion
        .review_conversations_by_file()
        .into_iter()
        .flat_map(|file| {
            std::iter::once(format!("{} ({} unresolved)", file.path, file.unresolved_count()))
                .chain(file.review_conversations.into_iter().map(|conversation| {
                    let lines = match &conversation.lines {
                        Some(lines) if lines.start() == lines.end() => format!("L{}", lines.start()),
                        Some(lines) => format!("L{}-L{}", lines.start(), lines.end()),
                        None => "file".to_string(),
                    };
                    let mut description = format!("  {} {lines}", conversation.id);
                    if conversation.is_outdated {
                        description.push_str(" outdated");
                    }
                    if conversation.is_resolved {
                        description.push_str(" resolved");
                    }
                    description
                }))
        })
        .collect()
}

#[gpui::test]
async fn test_viewed_pull_request_reads_review_conversations_and_pr_comments(
    cx: &mut TestAppContext,
) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    add_github_repository(&fakes, "octo", "app");
    add_pull_request(
        &fakes,
        vec![
            FakeReviewConversation {
                start_line: Some(10),
                original_start_line: Some(10),
                ..FakeReviewConversation::on("range", "src/lib.rs", 12)
                    .with_comment("alice", "Split this up")
                    .with_comment("me", "Done")
            },
            FakeReviewConversation {
                is_outdated: true,
                line: None,
                original_line: Some(4),
                is_resolved: true,
                resolved_by: Some("alice".into()),
                read_only: true,
                ..FakeReviewConversation::on("old", "src/main.rs", 4)
                    .with_comment("bob", "Typo")
            },
            FakeReviewConversation {
                comments: vec![FakeComment {
                    author: None,
                    diff_hunk: "@@ -1 +1 @@".into(),
                    ..FakeComment::new("ghost-comment", "", "Whole file")
                }],
                line: None,
                original_line: None,
                ..FakeReviewConversation::on("file", "README.md", 1)
            },
        ],
        vec![FakeComment::new("pr-1", "carol", "Looks good overall")],
    );
    let store = start_store(&fakes, cx);
    let _view = view(&store, cx);

    let discussion = discussion(&store, cx);
    let conversations = &discussion.review_conversations;
    assert_eq!(conversations.len(), 3);

    let range = &conversations[0];
    assert_eq!(range.id, "range");
    assert_eq!(range.path, "src/lib.rs");
    assert_eq!(range.lines, Some(10..=12));
    assert!(!range.on_old_side);
    assert!(!range.is_resolved && !range.is_outdated);
    assert!(range.can_reply && range.can_resolve && !range.can_unresolve);
    assert_eq!(range.diff_hunk, "@@ -1,1 +1,1 @@ src/lib.rs");
    assert_eq!(
        range
            .comments
            .iter()
            .map(|comment| format!("{}: {}", comment.author, comment.body))
            .collect::<Vec<_>>(),
        vec!["alice: Split this up", "me: Done"]
    );
    assert_eq!(
        range.comments[0].created_at.map(|time| time.to_rfc3339()),
        Some("2026-01-01T00:00:00+00:00".to_string())
    );

    let outdated = &conversations[1];
    assert_eq!(outdated.lines, Some(4..=4), "outdated ones keep their original line");
    assert!(outdated.is_outdated && outdated.is_resolved);
    assert_eq!(outdated.resolved_by.as_deref(), Some("alice"));
    assert!(!outdated.can_reply && !outdated.can_resolve && !outdated.can_unresolve);

    let file = &conversations[2];
    assert_eq!(file.lines, None);
    assert_eq!(file.comments[0].author, "ghost");
    assert_eq!(file.diff_hunk, "@@ -1 +1 @@");

    assert_eq!(
        discussion
            .pr_comments
            .iter()
            .map(|comment| format!("{}: {}", comment.author, comment.body))
            .collect::<Vec<_>>(),
        vec!["carol: Looks good overall"]
    );
}

#[gpui::test]
async fn test_pull_request_not_viewed_reads_no_discussion(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    add_github_repository(&fakes, "octo", "app");
    add_pull_request(
        &fakes,
        vec![FakeReviewConversation::on("a", "src/lib.rs", 1).with_comment("alice", "Hi")],
        Vec::new(),
    );
    let store = start_store(&fakes, cx);
    let (_fs, _project, _repository) = open_project(
        Some("feature"),
        "tip",
        &[("origin", "https://github.com/octo/app.git")],
        cx,
    )
    .await;
    assert_eq!(
        store.read_with(cx, |store, _| store.discussion(&key(12)).cloned()),
        None
    );
    assert_eq!(
        fakes
            .github
            .operations()
            .into_iter()
            .filter(|operation| operation != "BranchPullRequests")
            .collect::<Vec<_>>(),
        Vec::<String>::new()
    );
}

#[gpui::test]
async fn test_every_page_of_the_discussion_is_read(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    add_github_repository(&fakes, "octo", "app");
    let mut review_conversations = (0..150)
        .map(|index| {
            FakeReviewConversation::on(&format!("c{index}"), "src/lib.rs", index + 1)
                .with_comment("alice", "One")
        })
        .collect::<Vec<_>>();
    for index in 1..120 {
        review_conversations[0] =
            review_conversations[0].clone().with_comment("bob", &format!("Reply {index}"));
    }
    let pr_comments = (0..130)
        .map(|index| FakeComment::new(&format!("pr-{index}"), "carol", &format!("Comment {index}")))
        .collect();
    add_pull_request(&fakes, review_conversations, pr_comments);
    let store = start_store(&fakes, cx);
    let _view = view(&store, cx);

    let discussion = discussion(&store, cx);
    assert_eq!(discussion.review_conversations.len(), 150);
    assert_eq!(discussion.review_conversations[0].comments.len(), 120);
    assert_eq!(
        discussion.review_conversations[0].comments[119].body,
        "Reply 119"
    );
    assert_eq!(discussion.review_conversations[149].id, "c149");
    assert_eq!(discussion.pr_comments.len(), 130);
    assert_eq!(discussion.pr_comments[129].body, "Comment 129");
}

#[gpui::test]
async fn test_review_conversations_are_grouped_by_file_with_unresolved_first(
    cx: &mut TestAppContext,
) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    add_github_repository(&fakes, "octo", "app");
    add_pull_request(
        &fakes,
        vec![
            FakeReviewConversation {
                is_resolved: true,
                ..FakeReviewConversation::on("a-resolved", "a.rs", 1)
            },
            FakeReviewConversation::on("z-late", "z.rs", 30),
            FakeReviewConversation {
                is_outdated: true,
                ..FakeReviewConversation::on("z-outdated", "z.rs", 2)
            },
            FakeReviewConversation::on("z-early", "z.rs", 5),
            FakeReviewConversation {
                is_resolved: true,
                ..FakeReviewConversation::on("z-resolved", "z.rs", 1)
            },
            FakeReviewConversation::on("m", "m.rs", 7),
        ],
        Vec::new(),
    );
    let store = start_store(&fakes, cx);
    let _view = view(&store, cx);

    assert_eq!(
        describe_by_file(&discussion(&store, cx)),
        vec![
            "m.rs (1 unresolved)",
            "  m L7",
            "z.rs (3 unresolved)",
            "  z-early L5",
            "  z-late L30",
            "  z-outdated L2 outdated",
            "  z-resolved L1 resolved",
            "a.rs (0 unresolved)",
            "  a-resolved L1 resolved",
        ]
    );
}

#[gpui::test]
async fn test_reply_posts_to_the_review_conversation_and_shows_without_a_refresh(
    cx: &mut TestAppContext,
) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    add_github_repository(&fakes, "octo", "app");
    add_pull_request(
        &fakes,
        vec![FakeReviewConversation::on("a", "src/lib.rs", 3).with_comment("alice", "Why?")],
        Vec::new(),
    );
    let store = start_store(&fakes, cx);
    let _view = view(&store, cx);
    fakes.github.take_requests();

    let reply = store.update(cx, |store, cx| {
        store.reply_to_review_conversation(&key(12), "a".into(), "Because".into(), cx)
    });
    cx.run_until_parked();
    reply.await.expect("the reply should be posted");

    let mutation = fakes
        .github
        .requests()
        .into_iter()
        .find(|request| request.operation.as_deref() == Some("AddReviewConversationReply"))
        .expect("a reply mutation should be sent");
    assert_eq!(
        mutation.variables,
        Some(json!({ "threadId": "a", "body": "Because" }))
    );
    assert_eq!(
        discussion(&store, cx).review_conversations[0]
            .comments
            .iter()
            .map(|comment| format!("{}: {}", comment.author, comment.body))
            .collect::<Vec<_>>(),
        vec!["alice: Why?", "me: Because"]
    );
}

#[gpui::test]
async fn test_resolve_and_unresolve_update_the_tab_and_the_branch_count(
    cx: &mut TestAppContext,
) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    add_github_repository(&fakes, "octo", "app");
    add_pull_request(
        &fakes,
        vec![
            FakeReviewConversation::on("a", "src/lib.rs", 3).with_comment("alice", "Why?"),
            FakeReviewConversation::on("b", "src/lib.rs", 9).with_comment("alice", "And?"),
        ],
        Vec::new(),
    );
    let store = start_store(&fakes, cx);
    let (_fs, _project, repository) = open_project(
        Some("feature"),
        "tip",
        &[("origin", "https://github.com/octo/app.git")],
        cx,
    )
    .await;
    let _view = view(&store, cx);
    let branch_count = |store: &Entity<PullRequestStore>, cx: &mut TestAppContext| {
        store.read_with(cx, |store, _| {
            store
                .branch_pull_request(&repository)
                .pull_request()
                .map(|pull_request| pull_request.unresolved_review_conversations)
        })
    };
    let tab_count = |store: &Entity<PullRequestStore>, cx: &mut TestAppContext| {
        store.read_with(cx, |store, _| {
            store
                .pull_request(&key(12))
                .map(|pull_request| pull_request.unresolved_review_conversations)
        })
    };
    assert_eq!(branch_count(&store, cx), Some(2));
    assert_eq!(tab_count(&store, cx), Some(2));

    let resolve = store.update(cx, |store, cx| {
        store.set_review_conversation_resolved(&key(12), "a".into(), true, cx)
    });
    cx.run_until_parked();
    resolve.await.expect("resolving should succeed");
    assert_eq!(
        fakes.github.review_conversation("a").map(|conversation| conversation.is_resolved),
        Some(true)
    );
    let resolved = discussion(&store, cx).review_conversations[0].clone();
    assert!(resolved.is_resolved);
    assert_eq!(resolved.resolved_by.as_deref(), Some("me"));
    assert!(resolved.can_unresolve && !resolved.can_resolve);
    assert_eq!(tab_count(&store, cx), Some(1));
    assert_eq!(branch_count(&store, cx), Some(1));

    let unresolve = store.update(cx, |store, cx| {
        store.set_review_conversation_resolved(&key(12), "a".into(), false, cx)
    });
    cx.run_until_parked();
    unresolve.await.expect("unresolving should succeed");
    let mutation = fakes
        .github
        .requests()
        .into_iter()
        .rfind(|request| request.operation.as_deref() == Some("UnresolveReviewConversation"))
        .expect("an unresolve mutation should be sent");
    assert_eq!(mutation.variables, Some(json!({ "threadId": "a" })));
    assert!(!discussion(&store, cx).review_conversations[0].is_resolved);
    assert_eq!(tab_count(&store, cx), Some(2));
    assert_eq!(branch_count(&store, cx), Some(2));
}

#[gpui::test]
async fn test_mutation_errors_are_returned(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    add_github_repository(&fakes, "octo", "app");
    add_pull_request(
        &fakes,
        vec![FakeReviewConversation {
            read_only: true,
            ..FakeReviewConversation::on("locked", "src/lib.rs", 3).with_comment("alice", "Hm")
        }],
        Vec::new(),
    );
    let store = start_store(&fakes, cx);
    let _view = view(&store, cx);

    let resolve = store.update(cx, |store, cx| {
        store.set_review_conversation_resolved(&key(12), "locked".into(), true, cx)
    });
    cx.run_until_parked();
    assert_eq!(
        resolve.await.map_err(|error| error.to_string()),
        Err("You don't have permission to resolve this Review Conversation: Resource not \
             accessible by personal access token"
            .to_string())
    );

    let reply = store.update(cx, |store, cx| {
        store.reply_to_review_conversation(&key(12), "gone".into(), "Hello".into(), cx)
    });
    cx.run_until_parked();
    assert_eq!(
        reply.await.map_err(|error| error.to_string()),
        Err("This Review Conversation no longer exists on GitHub.".to_string())
    );

    let empty = store.update(cx, |store, cx| {
        store.reply_to_review_conversation(&key(12), "locked".into(), "  ".into(), cx)
    });
    assert_eq!(
        empty.await.map_err(|error| error.to_string()),
        Err("The reply is empty.".to_string())
    );
}

#[gpui::test]
async fn test_open_review_conversation_refreshes_with_the_pull_request(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    add_github_repository(&fakes, "octo", "app");
    add_pull_request(&fakes, Vec::new(), Vec::new());
    let store = start_store(&fakes, cx);
    let _view = view(&store, cx);
    assert_eq!(discussion(&store, cx).review_conversations.len(), 0);

    fakes
        .github
        .update_pull_request("github.com", "octo", "app", 12, |pull_request| {
            pull_request
                .review_conversations
                .push(FakeReviewConversation::on("new", "src/lib.rs", 1).with_comment("alice", "Hi"));
        });
    cx.executor().advance_clock(Duration::from_secs(2 * 60));
    cx.run_until_parked();
    assert_eq!(discussion(&store, cx).review_conversations.len(), 1);
}

#[gpui::test]
async fn test_repositories_of_a_pull_request(cx: &mut TestAppContext) {
    let fakes = init_test(cx);
    fakes.env.set("GH_TOKEN", "env-token");
    add_github_repository(&fakes, "octo", "app");
    add_pull_request(&fakes, Vec::new(), Vec::new());
    let store = start_store(&fakes, cx);
    let (_fs, _project, fork) = open_project(
        Some("feature"),
        "tip",
        &[
            ("origin", "https://github.com/me/app.git"),
            ("upstream", "https://github.com/octo/app.git"),
        ],
        cx,
    )
    .await;
    let _view = view(&store, cx);

    let found = store.read_with(cx, |store, cx| store.repositories_for(&key(12), cx));
    assert_eq!(
        found.iter().map(|repository| repository.entity_id()).collect::<Vec<_>>(),
        vec![fork.entity_id()]
    );
    let other = PullRequestKey {
        repository: GitHubRepository::new("github.com", "someone", "else"),
        number: 1,
    };
    assert_eq!(
        store
            .read_with(cx, |store, cx| store.repositories_for(&other, cx))
            .len(),
        0
    );
}
