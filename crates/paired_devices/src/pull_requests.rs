//! The Threads' GitHub pull requests, for Paired Devices. The Host makes every GitHub call, and
//! each request runs the same checks as in Zed.

use agent_client_protocol::{Error as RpcError, ErrorCode, JsonRpcResponse, v1};
use agent_ui::{ThreadId, thread_metadata_store::ThreadMetadataStore};
use anyhow::Result;
use collections::HashMap;
use github::{GitHubRepository, PullRequestKey, PullRequestStore};
use gpui::{App, Entity, Task};
use util::ResultExt as _;

use crate::{
    acp_endpoint::{
        AgentMessageResponse, CheckLog, CheckState, ChecksRollup, DiscussionMessageRequest,
        FixChecksMessageRequest, PullRequestCheck, PullRequestChecksRequest,
        PullRequestChecksResponse, PullRequestComment, PullRequestDiscussionRequest,
        PullRequestDiscussionResponse, PullRequestRef, PullRequestState, ReviewConversation,
        ThreadPullRequest, ThreadPullRequestsNotification,
    },
    threads::session_id,
};

/// The pull requests of every Thread a device can list, including the Threads that have none.
pub(crate) fn listed_pull_requests(cx: &App) -> HashMap<ThreadId, Vec<ThreadPullRequest>> {
    let (Some(store), Some(metadata)) = (
        PullRequestStore::global(cx),
        ThreadMetadataStore::try_global(cx),
    ) else {
        return HashMap::default();
    };
    let store = store.read(cx);
    metadata
        .read(cx)
        .entries()
        .filter(|metadata| !metadata.archived && !metadata.is_draft())
        .map(|metadata| {
            let pull_requests = store
                .linked_pull_requests(metadata.thread_id, cx)
                .into_iter()
                .map(|linked| {
                    let pull_request = linked.pull_request;
                    let repository = &pull_request.key.repository;
                    ThreadPullRequest {
                        host: repository.host.to_string(),
                        owner: repository.owner.to_string(),
                        name: repository.name.to_string(),
                        number: pull_request.key.number,
                        title: pull_request.title.to_string(),
                        url: pull_request.url.to_string(),
                        state: match pull_request.state {
                            github::PullRequestState::Draft => PullRequestState::Draft,
                            github::PullRequestState::Open => PullRequestState::Open,
                            github::PullRequestState::Merged => PullRequestState::Merged,
                            github::PullRequestState::Closed => PullRequestState::Closed,
                        },
                        checks: pull_request.checks.map(|checks| match checks {
                            github::ChecksStatus::Pending => ChecksRollup::Pending,
                            github::ChecksStatus::Passing => ChecksRollup::Passing,
                            github::ChecksStatus::Failing => ChecksRollup::Failing,
                        }),
                        unresolved_review_conversations: pull_request
                            .unresolved_review_conversations,
                        watching: store.watch_status(&pull_request.key).is_some_and(|watch| {
                            watch.thread_id == metadata.thread_id && watch.stop_reason.is_none()
                        }),
                        folder: linked.folder,
                    }
                })
                .collect();
            (metadata.thread_id, pull_requests)
        })
        .collect()
}

/// The `_zed/pull_requests` response: the listed Threads that have pull requests, most
/// recently updated first, like `session/list`.
pub(crate) fn pull_requests_response(cx: &App) -> Vec<ThreadPullRequestsNotification> {
    let Some(metadata) = ThreadMetadataStore::try_global(cx) else {
        return Vec::new();
    };
    let mut pull_requests = listed_pull_requests(cx);
    let mut threads = metadata
        .read(cx)
        .entries()
        .filter(|metadata| {
            pull_requests
                .get(&metadata.thread_id)
                .is_some_and(|list| !list.is_empty())
        })
        .map(|metadata| (metadata.updated_at, metadata.thread_id))
        .collect::<Vec<_>>();
    threads.sort_by_key(|(updated_at, _)| std::cmp::Reverse(*updated_at));
    threads
        .into_iter()
        .filter_map(|(_, thread_id)| {
            Some(ThreadPullRequestsNotification {
                session_id: session_id(thread_id),
                pull_requests: pull_requests.remove(&thread_id)?,
            })
        })
        .collect()
}

pub(crate) fn discussion(
    thread_id: ThreadId,
    request: PullRequestDiscussionRequest,
    responder: v1::Responder<PullRequestDiscussionResponse>,
    cx: &mut App,
) {
    let read = linked_store(thread_id, &request.pull_request, cx)
        .map(|(store, key)| store.update(cx, |store, cx| store.read_discussion(&key, cx)));
    respond_later(read, responder, cx, |discussion| {
        PullRequestDiscussionResponse {
            review_conversations: discussion
                .review_conversations_by_file()
                .into_iter()
                .flat_map(|file| file.review_conversations)
                .map(|conversation| ReviewConversation {
                    id: conversation.id.to_string(),
                    path: conversation.path.to_string(),
                    start_line: conversation.lines.as_ref().map(|lines| *lines.start()),
                    end_line: conversation.lines.as_ref().map(|lines| *lines.end()),
                    on_old_side: conversation.on_old_side,
                    is_resolved: conversation.is_resolved,
                    is_outdated: conversation.is_outdated,
                    resolved_by: conversation.resolved_by.map(|login| login.to_string()),
                    can_reply: conversation.can_reply,
                    can_resolve: conversation.can_resolve,
                    can_unresolve: conversation.can_unresolve,
                    diff_hunk: conversation.diff_hunk.to_string(),
                    comments: conversation.comments.into_iter().map(comment).collect(),
                })
                .collect(),
            pr_comments: discussion.pr_comments.into_iter().map(comment).collect(),
        }
    });
}

pub(crate) fn checks(
    thread_id: ThreadId,
    request: PullRequestChecksRequest,
    responder: v1::Responder<PullRequestChecksResponse>,
    cx: &mut App,
) {
    let read = linked_store(thread_id, &request.pull_request, cx)
        .map(|(store, key)| store.update(cx, |store, cx| store.read_checks(&key, cx)));
    respond_later(read, responder, cx, |checks| PullRequestChecksResponse {
        head_ref_name: checks.head_ref_name.to_string(),
        head_sha: checks.head_sha.to_string(),
        checks: checks
            .checks
            .into_iter()
            .map(|check| PullRequestCheck {
                name: check.name.to_string(),
                state: match check.state {
                    github::CheckState::Failed => CheckState::Failed,
                    github::CheckState::Pending => CheckState::Pending,
                    github::CheckState::Neutral => CheckState::Neutral,
                    github::CheckState::Skipped => CheckState::Skipped,
                    github::CheckState::Passed => CheckState::Passed,
                },
                url: check.url.map(|url| url.to_string()),
                log: check.log.map(|log| match log {
                    github::CheckLog::Tail(tail) => CheckLog::Tail {
                        text: tail.text,
                        truncated: tail.truncated,
                    },
                    github::CheckLog::Missing => CheckLog::Missing,
                    github::CheckLog::Unreadable(message) => CheckLog::Unreadable {
                        message: message.to_string(),
                    },
                }),
            })
            .collect(),
    });
}

pub(crate) fn discussion_message(
    thread_id: ThreadId,
    request: DiscussionMessageRequest,
    responder: v1::Responder<AgentMessageResponse>,
    cx: &mut App,
) {
    let message = linked_store(thread_id, &request.pull_request, cx).map(|(store, key)| {
        store.update(cx, |store, cx| {
            if request.review_conversation_ids.is_empty() && request.pr_comment_ids.is_empty() {
                store.unresolved_review_conversations_message(thread_id, &key, cx)
            } else {
                store.discussion_items_message(
                    thread_id,
                    &key,
                    request
                        .review_conversation_ids
                        .into_iter()
                        .map(Into::into)
                        .collect(),
                    request.pr_comment_ids.into_iter().map(Into::into).collect(),
                    cx,
                )
            }
        })
    });
    respond_later(message, responder, cx, |text| AgentMessageResponse { text });
}

pub(crate) fn fix_checks_message(
    thread_id: ThreadId,
    request: FixChecksMessageRequest,
    responder: v1::Responder<AgentMessageResponse>,
    cx: &mut App,
) {
    let message = linked_store(thread_id, &request.pull_request, cx).map(|(store, key)| {
        store.update(cx, |store, cx| {
            store.thread_fix_checks_message(thread_id, &key, cx)
        })
    });
    respond_later(message, responder, cx, |text| AgentMessageResponse { text });
}

fn comment(comment: github::Comment) -> PullRequestComment {
    PullRequestComment {
        id: comment.id.to_string(),
        author: comment.author.to_string(),
        body: comment.body.to_string(),
        created_at: comment.created_at.map(|created_at| created_at.to_rfc3339()),
        url: comment.url.to_string(),
    }
}

/// The store, when the pull request is one of the Thread's Linked Pull Requests, as in Zed,
/// where a Thread offers only its own.
fn linked_store(
    thread_id: ThreadId,
    pull_request: &PullRequestRef,
    cx: &App,
) -> Result<(Entity<PullRequestStore>, PullRequestKey), RpcError> {
    let key = PullRequestKey {
        repository: GitHubRepository::new(
            pull_request.host.to_lowercase(),
            pull_request.owner.clone(),
            pull_request.name.clone(),
        ),
        number: pull_request.number,
    };
    let not_linked =
        |error: anyhow::Error| RpcError::new(ErrorCode::RESOURCE_NOT_FOUND, error.to_string());
    let Some(store) = PullRequestStore::global(cx) else {
        return Err(not_linked(anyhow::anyhow!(
            "{}/{}#{} isn't linked to this Thread.",
            key.repository.owner,
            key.repository.name,
            key.number
        )));
    };
    store
        .read(cx)
        .linked_folder(thread_id, &key, cx)
        .map_err(not_linked)?;
    Ok((store, key))
}

/// Answers once the store's task finishes. Its errors are written for the user, as Zed shows
/// them.
fn respond_later<T: 'static, Response: JsonRpcResponse>(
    task: Result<Task<Result<T>>, RpcError>,
    responder: v1::Responder<Response>,
    cx: &mut App,
    to_response: impl FnOnce(T) -> Response + 'static,
) {
    let task = match task {
        Ok(task) => task,
        Err(error) => {
            responder.respond_with_error(error).log_err();
            return;
        }
    };
    cx.spawn(async move |_| {
        let result = match task.await {
            Ok(value) => responder.respond(to_response(value)),
            Err(error) => responder.respond_with_error(RpcError::new(
                ErrorCode::INTERNAL_ERROR,
                format!("{error:#}"),
            )),
        };
        result.log_err();
    })
    .detach();
}
