//! What a Paired Device sees of the Threads' GitHub pull requests, with GitHub faked at the
//! HTTP boundary as in the `github` crate's store tests.

use std::path::{Path, PathBuf};
use std::time::Duration;

use agent_client_protocol::ErrorCode;
use agent_ui::ThreadId;
use git::repository::{Upstream, UpstreamTracking, UpstreamTrackingStatus};
use github::test_support::{
    FakeCheck, FakeComment, FakeGitHubDependencies, FakePullRequest, FakeRepository,
    FakeReviewConversation,
};
use github::{DiscussionItem, GitHubRepository, PullRequestKey, PullRequestStore};
use gpui::{Entity, TestAppContext};
use project::Project;
use serde_json::json;
use util::path;

use super::{DeviceNotification, TestDevice, ThreadsHost, session_id_of};
use crate::{
    CheckLog, CheckState, ChecksRollup, DiscussionMessageRequest, FixChecksMessageRequest,
    PullRequestCheck, PullRequestChecksRequest, PullRequestComment, PullRequestDiscussionRequest,
    PullRequestDiscussionResponse, PullRequestRef, PullRequestState, PullRequestsRequest,
    ReviewConversation, ThreadPullRequest, ThreadPullRequestsNotification,
};

const PROJECT: &str = path!("/project");

/// A Host whose `/project` repository has `feature` checked out, pushed to
/// `github.com/octo/app`, where `pull_request` is open from it, with a connected device.
struct GitHubHost {
    threads_host: ThreadsHost,
    fakes: FakeGitHubDependencies,
    store: Entity<PullRequestStore>,
    device: TestDevice,
    _project: Entity<Project>,
}

impl GitHubHost {
    async fn new(
        db_name: &'static str,
        pull_request: FakePullRequest,
        cx: &mut TestAppContext,
    ) -> Self {
        let threads_host = ThreadsHost::new(db_name, cx).await;
        cx.update(|cx| {
            git::GitHostingProviderRegistry::default_global(cx);
            git_hosting_providers::init(cx);
        });
        let fakes = FakeGitHubDependencies::new();
        fakes.env.set("GH_TOKEN", "env-token");
        fakes.github.add_repository(
            "github.com",
            "octo",
            "app",
            FakeRepository {
                default_branch: "main".into(),
                parent: None,
            },
        );
        fakes
            .github
            .add_pull_request("github.com", "octo", "app", pull_request);
        let store = cx.update(|cx| PullRequestStore::init_global(fakes.dependencies(), cx));
        cx.run_until_parked();

        let fs = threads_host.app_state.fs.as_fake();
        fs.insert_tree(PROJECT, json!({ ".git": {} })).await;
        fs.with_git_state(&Path::new(PROJECT).join(".git"), true, |state| {
            state
                .remotes
                .insert("origin".into(), "https://github.com/octo/app.git".into());
            state.branches.insert("feature".into());
            state.branch_upstreams.insert(
                "feature".into(),
                Upstream {
                    ref_name: "refs/remotes/origin/feature".into(),
                    tracking: UpstreamTracking::Tracked(UpstreamTrackingStatus {
                        ahead: 0,
                        behind: 0,
                    }),
                },
            );
            state.current_branch_name = Some("feature".into());
            state.refs.insert("HEAD".into(), "tip".into());
        })
        .expect("the repository should exist");
        let project =
            Project::test(threads_host.app_state.fs.clone(), [Path::new(PROJECT)], cx).await;
        cx.run_until_parked();

        let device = threads_host.connect_device(cx).await;
        Self {
            threads_host,
            fakes,
            store,
            device,
            _project: project,
        }
    }

    fn save_thread(
        &self,
        session_id: Option<&str>,
        archived: bool,
        cx: &mut TestAppContext,
    ) -> ThreadId {
        self.threads_host
            .save_thread(session_id, &[PROJECT], None, archived, cx)
    }

    /// Reads the pull requests again, as when Zed's window gets focus.
    fn refresh(&self, cx: &mut TestAppContext) {
        cx.executor().advance_clock(Duration::from_secs(60));
        self.store
            .update(cx, |store, cx| store.window_activated(cx));
        cx.run_until_parked();
    }

    fn take_pull_request_notifications(&self) -> Vec<ThreadPullRequestsNotification> {
        self.device
            .take_notifications()
            .into_iter()
            .filter_map(|notification| match notification {
                DeviceNotification::PullRequests(notification) => Some(notification),
                _ => None,
            })
            .collect()
    }
}

fn key(number: u64) -> PullRequestKey {
    PullRequestKey {
        repository: GitHubRepository::new("github.com", "octo", "app"),
        number,
    }
}

fn reference(number: u64) -> PullRequestRef {
    PullRequestRef {
        host: "github.com".into(),
        owner: "octo".into(),
        name: "app".into(),
        number,
    }
}

fn entry(
    checks: Option<ChecksRollup>,
    unresolved_review_conversations: usize,
) -> ThreadPullRequest {
    ThreadPullRequest {
        host: "github.com".into(),
        owner: "octo".into(),
        name: "app".into(),
        number: 12,
        title: "Pull request 12".into(),
        url: "https://github.com/octo/app/pull/12".into(),
        state: PullRequestState::Open,
        checks,
        unresolved_review_conversations,
        watching: false,
        folder: PathBuf::from(PROJECT),
    }
}

/// `octo/app#12` with two Review Conversations, one resolved, a PR Comment, and checks of
/// which a GitHub Actions job failed.
fn pull_request() -> FakePullRequest {
    FakePullRequest {
        checks: Some("FAILURE"),
        review_conversations: vec![
            FakeReviewConversation {
                is_resolved: true,
                resolved_by: Some("alice".into()),
                ..FakeReviewConversation::on("done", "src/lib.rs", 2).with_comment("alice", "Typo")
            },
            FakeReviewConversation {
                start_line: Some(3),
                original_start_line: Some(3),
                ..FakeReviewConversation::on("open", "src/lib.rs", 5)
                    .with_comment("alice", "Split this up")
            },
        ],
        pr_comments: vec![FakeComment::new("pr-1", "carol", "Please add tests")],
        check_contexts: vec![
            FakeCheck::status("lint", "SUCCESS", "https://ci.example.com/lint"),
            FakeCheck::actions_job(7, "CI", "test", "FAILURE"),
        ],
        ..FakePullRequest::open(12, "octo", "app", "feature", "tip")
    }
}

#[gpui::test]
async fn test_device_lists_the_pull_requests_of_listed_threads(cx: &mut TestAppContext) {
    let host = GitHubHost::new(
        "test_device_lists_the_pull_requests_of_listed_threads",
        pull_request(),
        cx,
    )
    .await;
    let thread_id = host.save_thread(Some("saved"), false, cx);
    host.save_thread(None, false, cx);
    host.save_thread(Some("archived"), true, cx);

    let response = host
        .device
        .request(PullRequestsRequest {})
        .await
        .expect("the Host should list pull requests");
    assert_eq!(
        response.threads,
        vec![ThreadPullRequestsNotification {
            session_id: session_id_of(thread_id),
            pull_requests: vec![entry(Some(ChecksRollup::Failing), 1)],
        }],
        "drafts and archived Threads aren't listed, so their pull requests aren't either"
    );
}

#[gpui::test]
async fn test_pull_request_changes_reach_devices_for_listed_threads_only(cx: &mut TestAppContext) {
    let host = GitHubHost::new(
        "test_pull_request_changes_reach_devices_for_listed_threads_only",
        pull_request(),
        cx,
    )
    .await;
    host.save_thread(None, false, cx);
    assert_eq!(
        host.take_pull_request_notifications(),
        Vec::new(),
        "a draft isn't listed"
    );
    let thread_id = host.save_thread(Some("saved"), false, cx);
    assert_eq!(
        host.take_pull_request_notifications(),
        vec![ThreadPullRequestsNotification {
            session_id: session_id_of(thread_id),
            pull_requests: vec![entry(Some(ChecksRollup::Failing), 1)],
        }]
    );

    host.fakes
        .github
        .update_pull_request("github.com", "octo", "app", 12, |pull_request| {
            pull_request.checks = Some("SUCCESS");
            pull_request.review_conversations[1].is_resolved = true;
        });
    host.refresh(cx);
    assert_eq!(
        host.take_pull_request_notifications(),
        vec![ThreadPullRequestsNotification {
            session_id: session_id_of(thread_id),
            pull_requests: vec![entry(Some(ChecksRollup::Passing), 0)],
        }]
    );

    host.refresh(cx);
    assert_eq!(
        host.take_pull_request_notifications(),
        Vec::new(),
        "nothing changed"
    );

    host.store
        .update(cx, |store, cx| {
            store.watch_pull_request(thread_id, &key(12), cx)
        })
        .await
        .expect("the Thread should watch its pull request");
    cx.run_until_parked();
    assert_eq!(
        host.take_pull_request_notifications(),
        vec![ThreadPullRequestsNotification {
            session_id: session_id_of(thread_id),
            pull_requests: vec![ThreadPullRequest {
                watching: true,
                ..entry(Some(ChecksRollup::Passing), 0)
            }],
        }]
    );
}

#[gpui::test]
async fn test_device_reads_review_conversations_and_pr_comments(cx: &mut TestAppContext) {
    let host = GitHubHost::new(
        "test_device_reads_review_conversations_and_pr_comments",
        pull_request(),
        cx,
    )
    .await;
    let thread_id = host.save_thread(Some("saved"), false, cx);

    let response = host
        .device
        .request(PullRequestDiscussionRequest {
            session_id: session_id_of(thread_id),
            pull_request: reference(12),
        })
        .await
        .expect("the Host should read the discussion");
    let comment = |id: &str, author: &str, body: &str, created_at: &str| PullRequestComment {
        id: id.into(),
        author: author.into(),
        body: body.into(),
        created_at: Some(created_at.into()),
        url: format!("https://github.com/comment/{id}"),
    };
    assert_eq!(
        response,
        PullRequestDiscussionResponse {
            review_conversations: vec![
                ReviewConversation {
                    id: "open".into(),
                    path: "src/lib.rs".into(),
                    start_line: Some(3),
                    end_line: Some(5),
                    on_old_side: false,
                    is_resolved: false,
                    is_outdated: false,
                    resolved_by: None,
                    can_reply: true,
                    can_resolve: true,
                    can_unresolve: false,
                    diff_hunk: "@@ -1,1 +1,1 @@ src/lib.rs".into(),
                    comments: vec![comment(
                        "open-comment-0",
                        "alice",
                        "Split this up",
                        "2026-01-01T00:00:00+00:00"
                    )],
                },
                ReviewConversation {
                    id: "done".into(),
                    path: "src/lib.rs".into(),
                    start_line: Some(2),
                    end_line: Some(2),
                    on_old_side: false,
                    is_resolved: true,
                    is_outdated: false,
                    resolved_by: Some("alice".into()),
                    can_reply: true,
                    can_resolve: false,
                    can_unresolve: true,
                    diff_hunk: "@@ -1,1 +1,1 @@ src/lib.rs".into(),
                    comments: vec![comment(
                        "done-comment-0",
                        "alice",
                        "Typo",
                        "2026-01-01T00:00:00+00:00"
                    )],
                },
            ],
            pr_comments: vec![comment(
                "pr-1",
                "carol",
                "Please add tests",
                "2026-01-01T00:00:00+00:00"
            )],
        },
        "unresolved Review Conversations come first, as in the PR tab"
    );
}

#[gpui::test]
async fn test_device_reads_checks_with_the_log_tails_of_failed_jobs(cx: &mut TestAppContext) {
    let host = GitHubHost::new(
        "test_device_reads_checks_with_the_log_tails_of_failed_jobs",
        pull_request(),
        cx,
    )
    .await;
    host.fakes
        .github
        .set_job_log("github.com", "octo", "app", 7, "compiling\nerror: boom\n");
    let thread_id = host.save_thread(Some("saved"), false, cx);

    let response = host
        .device
        .request(PullRequestChecksRequest {
            session_id: session_id_of(thread_id),
            pull_request: reference(12),
        })
        .await
        .expect("the Host should read the checks");
    assert_eq!(response.head_ref_name, "feature");
    assert_eq!(response.head_sha, "tip");
    assert_eq!(
        response
            .checks
            .iter()
            .map(|check| (check.name.as_str(), check.state, check.log.clone()))
            .collect::<Vec<_>>(),
        vec![
            (
                "CI / test (pull_request)",
                CheckState::Failed,
                Some(CheckLog::Tail {
                    text: "compiling\nerror: boom".into(),
                    truncated: false,
                }),
            ),
            ("lint", CheckState::Passed, None),
        ]
    );
    assert_eq!(
        response.checks.last(),
        Some(&PullRequestCheck {
            name: "lint".into(),
            state: CheckState::Passed,
            url: Some("https://ci.example.com/lint".into()),
            log: None,
        })
    );
}

#[gpui::test]
async fn test_send_to_agent_text_is_what_zed_would_insert(cx: &mut TestAppContext) {
    let host = GitHubHost::new(
        "test_send_to_agent_text_is_what_zed_would_insert",
        pull_request(),
        cx,
    )
    .await;
    host.fakes
        .github
        .set_job_log("github.com", "octo", "app", 7, "error: boom\n");
    let thread_id = host.save_thread(Some("saved"), false, cx);
    let discussion_request =
        |review_conversation_ids: &[&str], pr_comment_ids: &[&str]| DiscussionMessageRequest {
            session_id: session_id_of(thread_id),
            pull_request: reference(12),
            review_conversation_ids: review_conversation_ids
                .iter()
                .map(|id| id.to_string())
                .collect(),
            pr_comment_ids: pr_comment_ids.iter().map(|id| id.to_string()).collect(),
        };

    // Without IDs: the unresolved Review Conversations, as the Thread's badge sends them.
    let unresolved = host
        .device
        .request(discussion_request(&[], &[]))
        .await
        .expect("the Host should prepare the message")
        .text;
    let badge_message = host
        .store
        .update(cx, |store, cx| {
            store.unresolved_review_conversations_message(thread_id, &key(12), cx)
        })
        .await
        .expect("Zed should prepare the message");
    assert_eq!(unresolved, badge_message);
    assert!(unresolved.contains("Split this up") && !unresolved.contains("Typo"));

    // With IDs: those, in the PR tab's order.
    let chosen = host
        .device
        .request(discussion_request(&["done", "open"], &["pr-1"]))
        .await
        .expect("the Host should prepare the message")
        .text;
    let discussion = host
        .store
        .update(cx, |store, cx| store.read_discussion(&key(12), cx))
        .await
        .expect("Zed should read the discussion");
    let items = discussion
        .review_conversations_by_file()
        .into_iter()
        .flat_map(|file| file.review_conversations)
        .map(DiscussionItem::ReviewConversation)
        .chain(
            discussion
                .pr_comments
                .into_iter()
                .map(DiscussionItem::PrComment),
        )
        .collect::<Vec<_>>();
    let tab_message = host.store.read_with(cx, |store, cx| {
        store.send_to_agent_message(&key(12), Path::new(PROJECT), &items, cx)
    });
    assert_eq!(chosen, tab_message);

    let fix_checks = host
        .device
        .request(FixChecksMessageRequest {
            session_id: session_id_of(thread_id),
            pull_request: reference(12),
        })
        .await
        .expect("the Host should prepare the message")
        .text;
    let fix_with_agent = host
        .store
        .update(cx, |store, cx| {
            store.fix_checks_hand_off(&key(12), "project".into(), PathBuf::from(PROJECT), cx)
        })
        .await
        .expect("Zed should prepare the hand-off")
        .message;
    assert_eq!(fix_checks, fix_with_agent);
    assert!(fix_checks.contains("error: boom"));
}

#[gpui::test]
async fn test_pull_request_requests_fail_as_in_zed(cx: &mut TestAppContext) {
    let host = GitHubHost::new(
        "test_pull_request_requests_fail_as_in_zed",
        FakePullRequest {
            check_contexts: vec![FakeCheck::actions_job(7, "CI", "test", "SUCCESS")],
            ..FakePullRequest::open(12, "octo", "app", "feature", "tip")
        },
        cx,
    )
    .await;
    let thread_id = host.save_thread(Some("saved"), false, cx);

    let unknown_thread = host
        .device
        .request(PullRequestChecksRequest {
            session_id: session_id_of(ThreadId::new()),
            pull_request: reference(12),
        })
        .await
        .expect_err("there's no such Thread");
    assert_eq!(unknown_thread.code, ErrorCode::RESOURCE_NOT_FOUND);

    let not_linked = host
        .device
        .request(PullRequestDiscussionRequest {
            session_id: session_id_of(thread_id),
            pull_request: reference(99),
        })
        .await
        .expect_err("a Thread only offers its own pull requests");
    assert_eq!(
        (not_linked.code, not_linked.message.as_str()),
        (
            ErrorCode::RESOURCE_NOT_FOUND,
            "octo/app#99 isn't linked to this Thread."
        )
    );

    let no_unresolved = host
        .device
        .request(DiscussionMessageRequest {
            session_id: session_id_of(thread_id),
            pull_request: reference(12),
            review_conversation_ids: Vec::new(),
            pr_comment_ids: Vec::new(),
        })
        .await
        .expect_err("there's nothing to send");
    assert_eq!(
        (no_unresolved.code, no_unresolved.message.as_str()),
        (
            ErrorCode::INTERNAL_ERROR,
            "octo/app#12 has no unresolved Review Conversations."
        )
    );

    let unknown_id = host
        .device
        .request(DiscussionMessageRequest {
            session_id: session_id_of(thread_id),
            pull_request: reference(12),
            review_conversation_ids: vec!["gone".into()],
            pr_comment_ids: Vec::new(),
        })
        .await
        .expect_err("the Review Conversation isn't on the pull request");
    assert_eq!(
        (unknown_id.code, unknown_id.message.as_str()),
        (
            ErrorCode::INTERNAL_ERROR,
            "octo/app#12 has nothing with the ID gone. It may have been deleted."
        )
    );

    let nothing_failed = host
        .device
        .request(FixChecksMessageRequest {
            session_id: session_id_of(thread_id),
            pull_request: reference(12),
        })
        .await
        .expect_err("no check failed");
    assert_eq!(
        (nothing_failed.code, nothing_failed.message.as_str()),
        (
            ErrorCode::INTERNAL_ERROR,
            "No checks failed on octo/app#12."
        )
    );
}
