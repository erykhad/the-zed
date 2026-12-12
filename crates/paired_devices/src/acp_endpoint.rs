//! The Host's side of ACP. Toward each Paired Device the Host acts as an ACP
//! agent, and each Thread is an ACP session (ADR 0002).

use std::path::PathBuf;

use agent_client_protocol::{
    Agent, Client, ConnectTo, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse,
    schema::ProtocolVersion,
    v1::{self, schema as acp},
};
use futures::channel::{mpsc, oneshot};
use gpui::App;
use release_channel::AppVersion;
use serde::{Deserialize, Serialize};

use crate::threads::ThreadStatus;

/// The Host's end of a device connection, for sending notifications.
pub(crate) type DeviceConnectionTo = v1::ConnectionTo<Client>;

/// `_zed/thread_status`: a Thread's status changed. Sent for every Thread a device can list,
/// whether or not the device loaded it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonRpcNotification)]
#[notification(method = "_zed/thread_status")]
#[serde(rename_all = "camelCase")]
pub struct ThreadStatusNotification {
    pub session_id: acp::SessionId,
    pub status: ThreadStatus,
}

/// `_zed/changed_files`: the files a Thread has changed that nobody has kept or rejected yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_zed/changed_files", response = ChangedFilesResponse)]
#[serde(rename_all = "camelCase")]
pub struct ChangedFilesRequest {
    pub session_id: acp::SessionId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonRpcResponse)]
#[serde(rename_all = "camelCase")]
pub struct ChangedFilesResponse {
    pub files: Vec<ChangedFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangedFile {
    pub path: PathBuf,
    pub lines_added: u32,
    pub lines_removed: u32,
}

/// `_zed/message_queue`: the messages waiting in a Thread's queue, sent to each device that
/// loaded the Thread when it loads and whenever the queue changes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonRpcNotification)]
#[notification(method = "_zed/message_queue")]
#[serde(rename_all = "camelCase")]
pub struct MessageQueueNotification {
    pub session_id: acp::SessionId,
    pub messages: Vec<QueuedMessage>,
    /// Whether the queue waits for the user instead of sending when the turn ends, for example
    /// after the Thread was stopped.
    pub paused: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueuedMessage {
    /// Unique within the Thread's queue.
    pub id: u64,
    pub content: Vec<acp::ContentBlock>,
}

/// `_zed/permission_withdrawn`: a permission request the Host sent this device was answered
/// elsewhere, or no longer needs an answer. The device should stop showing it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonRpcNotification)]
#[notification(method = "_zed/permission_withdrawn")]
#[serde(rename_all = "camelCase")]
pub struct PermissionWithdrawnNotification {
    pub session_id: acp::SessionId,
    pub tool_call_id: acp::ToolCallId,
    /// Matches `_meta.zed.requestId` of the withdrawn `session/request_permission`.
    pub request_id: String,
}

/// `_zed/projects`: every Project Zed knows, where a device can start a Thread.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_zed/projects", response = ProjectsResponse)]
#[serde(rename_all = "camelCase")]
pub struct ProjectsRequest {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonRpcResponse)]
#[serde(rename_all = "camelCase")]
pub struct ProjectsResponse {
    pub projects: Vec<KnownProject>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnownProject {
    /// Pass it as `_meta.zed.projectId` to `session/new` to start a Thread in this Project.
    pub id: String,
    pub name: String,
    /// The Project's folders. On a remote host, they're paths on that host.
    pub paths: Vec<PathBuf>,
    pub remote: Option<RemoteHost>,
    /// Set when the Project is on a remote computer that Zed can't reach now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<UnavailableProject>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteHost {
    pub kind: RemoteKind,
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteKind {
    Ssh,
    Wsl,
    Docker,
    /// A kind of remote computer this version of the API doesn't name.
    Other,
}

/// Why a remote Project can't be reached now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnavailableProject {
    pub reason: UnavailableReason,
    /// Written for the user.
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnavailableReason {
    /// Reconnecting needs a password or passphrase, which only the computer can give.
    NeedsAuthentication,
    /// A window lost its connection to the remote computer and stopped reconnecting.
    Disconnected,
    /// A window is reconnecting to the remote computer.
    Reconnecting,
}

/// `_zed/agents`: the agents a device can start a Thread with.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_zed/agents", response = AgentsResponse)]
#[serde(rename_all = "camelCase")]
pub struct AgentsRequest {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonRpcResponse)]
#[serde(rename_all = "camelCase")]
pub struct AgentsResponse {
    pub agents: Vec<AvailableAgent>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AvailableAgent {
    /// Pass it as `_meta.zed.agent` to `session/new` to start a Thread with this agent.
    pub id: String,
    pub name: String,
}

/// A pull request, as the `_zed/*` pull request methods take it. Copy the fields from a
/// `_zed/pull_requests` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestRef {
    /// The GitHub host, such as `github.com`.
    pub host: String,
    pub owner: String,
    /// The repository's name.
    pub name: String,
    pub number: u64,
}

/// `_zed/pull_requests`: the pull requests of every Thread a device can list that has any.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_zed/pull_requests", response = PullRequestsResponse)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestsRequest {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonRpcResponse)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestsResponse {
    pub threads: Vec<ThreadPullRequestsNotification>,
}

/// `_zed/thread_pull_requests`: a listed Thread's pull requests changed. Also an entry of the
/// `_zed/pull_requests` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonRpcNotification)]
#[notification(method = "_zed/thread_pull_requests")]
#[serde(rename_all = "camelCase")]
pub struct ThreadPullRequestsNotification {
    pub session_id: acp::SessionId,
    pub pull_requests: Vec<ThreadPullRequest>,
}

/// One of a Thread's Linked Pull Requests, as its badge in Zed shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadPullRequest {
    pub host: String,
    pub owner: String,
    pub name: String,
    pub number: u64,
    pub title: String,
    pub url: String,
    pub state: PullRequestState,
    /// The rollup of the head commit's checks. `None` when it has none.
    pub checks: Option<ChecksRollup>,
    pub unresolved_review_conversations: usize,
    /// Whether this Thread watches the pull request for new Review Conversations.
    pub watching: bool,
    /// Whether this Thread's Watch also wakes the agent when checks fail. `false` while the
    /// Thread doesn't watch the pull request.
    #[serde(default)]
    pub wakes_on_failed_checks: bool,
    /// The Thread's folder the pull request belongs to.
    pub folder: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PullRequestState {
    Draft,
    Open,
    Merged,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChecksRollup {
    Pending,
    Passing,
    Failing,
}

/// `_zed/pull_request_discussion`: the Review Conversations and PR Comments of one of a
/// Thread's pull requests, as the PR tab shows them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_zed/pull_request_discussion", response = PullRequestDiscussionResponse)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestDiscussionRequest {
    pub session_id: acp::SessionId,
    pub pull_request: PullRequestRef,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonRpcResponse)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestDiscussionResponse {
    /// By file: files with unresolved ones first, then by path. In a file, unresolved before
    /// resolved, current before outdated, then by line.
    pub review_conversations: Vec<ReviewConversation>,
    /// Oldest first.
    pub pr_comments: Vec<PullRequestComment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewConversation {
    pub id: String,
    /// The file's path in the repository.
    pub path: String,
    /// The 1-based first line, in the file as of the pull request's head, or the line it was
    /// left on when it's outdated. `None` when it's on the whole file.
    pub start_line: Option<u32>,
    pub end_line: Option<u32>,
    /// Whether it's on removed lines.
    pub on_old_side: bool,
    pub is_resolved: bool,
    pub is_outdated: bool,
    pub resolved_by: Option<String>,
    pub can_reply: bool,
    pub can_resolve: bool,
    pub can_unresolve: bool,
    pub diff_hunk: String,
    pub comments: Vec<PullRequestComment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestComment {
    pub id: String,
    pub author: String,
    /// GitHub-flavored Markdown.
    pub body: String,
    pub created_at: Option<String>,
    pub url: String,
}

/// `_zed/pull_request_checks`: the checks on one of a Thread's pull requests, with the log
/// tails of failed GitHub Actions jobs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_zed/pull_request_checks", response = PullRequestChecksResponse)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestChecksRequest {
    pub session_id: acp::SessionId,
    pub pull_request: PullRequestRef,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonRpcResponse)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestChecksResponse {
    pub head_ref_name: String,
    pub head_sha: String,
    /// Failed first, then pending, neutral, skipped and passed, each by name.
    pub checks: Vec<PullRequestCheck>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestCheck {
    pub name: String,
    pub state: CheckState,
    pub url: Option<String>,
    /// Read only for failed GitHub Actions jobs.
    pub log: Option<CheckLog>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckState {
    Failed,
    Pending,
    Neutral,
    Skipped,
    Passed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CheckLog {
    /// The log's last lines. `truncated` says lines before `text` were left out.
    Tail { text: String, truncated: bool },
    /// GitHub has no log for the job, such as when it expired.
    Missing,
    /// Reading the log failed. `message` is written for the user.
    Unreadable { message: String },
}

/// `_zed/discussion_message`: the "Send to agent" message for Review Conversations and PR
/// Comments, for the device to put in its message box. Without IDs, it's about every
/// unresolved Review Conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_zed/discussion_message", response = AgentMessageResponse)]
#[serde(rename_all = "camelCase")]
pub struct DiscussionMessageRequest {
    pub session_id: acp::SessionId,
    pub pull_request: PullRequestRef,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub review_conversation_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pr_comment_ids: Vec<String>,
}

/// `_zed/fix_checks_message`: the "Fix with agent" message for a pull request's failed
/// checks, for the device to put in its message box.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_zed/fix_checks_message", response = AgentMessageResponse)]
#[serde(rename_all = "camelCase")]
pub struct FixChecksMessageRequest {
    pub session_id: acp::SessionId,
    pub pull_request: PullRequestRef,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonRpcResponse)]
#[serde(rename_all = "camelCase")]
pub struct AgentMessageResponse {
    /// The message, as Zed would put it in the Thread's message box. Nothing is sent.
    pub text: String,
}

/// `_zed/resolve_review_conversation`: resolves or unresolves a Review Conversation, as the
/// PR tab's Resolve and Unresolve buttons do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_zed/resolve_review_conversation", response = PullRequestActionResponse)]
#[serde(rename_all = "camelCase")]
pub struct ResolveReviewConversationRequest {
    pub session_id: acp::SessionId,
    pub pull_request: PullRequestRef,
    pub review_conversation_id: String,
    pub resolved: bool,
}

/// `_zed/reply_to_review_conversation`: replies to a Review Conversation, as the PR tab's
/// Reply does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_zed/reply_to_review_conversation", response = PullRequestActionResponse)]
#[serde(rename_all = "camelCase")]
pub struct ReplyToReviewConversationRequest {
    pub session_id: acp::SessionId,
    pub pull_request: PullRequestRef,
    pub review_conversation_id: String,
    /// GitHub-flavored Markdown. Leading and trailing whitespace is dropped.
    pub body: String,
}

/// `_zed/set_watch`: turns the Thread's Watch of the pull request on or off, as the Thread
/// badge's Watch PR toggle does. Turning it on moves a Watch another Thread holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_zed/set_watch", response = SetWatchResponse)]
#[serde(rename_all = "camelCase")]
pub struct SetWatchRequest {
    pub session_id: acp::SessionId,
    pub pull_request: PullRequestRef,
    pub watching: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonRpcResponse)]
#[serde(rename_all = "camelCase")]
pub struct SetWatchResponse {
    /// What Zed shows in a toast, when the Watch moved from another Thread.
    pub notice: Option<String>,
}

/// `_zed/set_wake_on_failed_checks`: turns the Watch's option to also wake the agent on
/// failed checks on or off.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_zed/set_wake_on_failed_checks", response = PullRequestActionResponse)]
#[serde(rename_all = "camelCase")]
pub struct SetWakeOnFailedChecksRequest {
    pub session_id: acp::SessionId,
    pub pull_request: PullRequestRef,
    pub wake: bool,
}

/// `_zed/merge_options`: how the pull request can be merged now, read from GitHub, as the
/// merge dialog shows it when it opens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_zed/merge_options", response = MergeOptionsResponse)]
#[serde(rename_all = "camelCase")]
pub struct MergeOptionsRequest {
    pub session_id: acp::SessionId,
    pub pull_request: PullRequestRef,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonRpcResponse)]
#[serde(rename_all = "camelCase")]
pub struct MergeOptionsResponse {
    /// The head commit Zed shows. Pass it back to merge only this commit.
    pub head_sha: String,
    /// The methods the repository allows, in GitHub's order.
    pub allowed_methods: Vec<MergeMethod>,
    /// The method last used in Zed for the repository while it's still allowed, else the first
    /// allowed one.
    pub default_method: Option<MergeMethod>,
    /// Why merging isn't possible now. `None` when it is.
    pub blocker: Option<MergeBlocker>,
    pub auto_merge: AutoMergeState,
    /// Local commits the pull request doesn't have. Merging then needs the user's confirmation.
    pub unpushed_commits: Option<UnpushedCommits>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeMethod {
    Merge,
    Squash,
    Rebase,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeBlocker {
    pub reason: MergeBlockReason,
    /// Written for the user, as the merge dialog shows it.
    pub description: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeBlockReason {
    Merged,
    Closed,
    Draft,
    Conflicts,
    /// The base branch requires the branch to be up to date first.
    Behind,
    /// Required checks haven't finished. The only reason auto-merge waits out.
    PendingChecks,
    FailingChecks,
    ChangesRequested,
    ReviewRequired,
    /// Another rule of the base branch, such as required signatures.
    Rules,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AutoMergeState {
    Unavailable,
    /// Only pending checks block the merge, and the token may turn auto-merge on.
    Available,
    /// GitHub merges the pull request once its checks pass.
    Enabled {
        method: Option<MergeMethod>,
        #[serde(rename = "canDisable")]
        can_disable: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnpushedCommits {
    pub branch: String,
    /// `None` when the branch has no upstream to count against.
    pub count: Option<u32>,
    /// Such as "2 commits not pushed", as Zed's Merge button says it.
    pub label: String,
}

/// `_zed/merge_pull_request`: merges the pull request, as the merge dialog's Merge button does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_zed/merge_pull_request", response = PullRequestActionResponse)]
#[serde(rename_all = "camelCase")]
pub struct MergePullRequestRequest {
    pub session_id: acp::SessionId,
    pub pull_request: PullRequestRef,
    pub method: MergeMethod,
    /// The head commit the user saw. GitHub refuses the merge if the pull request moved on.
    pub head_sha: String,
    /// The user agreed to merge without the local commits the pull request doesn't have.
    #[serde(default)]
    pub confirm_unpushed_commits: bool,
}

/// `_zed/enable_auto_merge`: turns on auto-merge, as the merge dialog's Enable Auto-Merge
/// button does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_zed/enable_auto_merge", response = PullRequestActionResponse)]
#[serde(rename_all = "camelCase")]
pub struct EnableAutoMergeRequest {
    pub session_id: acp::SessionId,
    pub pull_request: PullRequestRef,
    pub method: MergeMethod,
    pub head_sha: String,
    #[serde(default)]
    pub confirm_unpushed_commits: bool,
}

/// `_zed/disable_auto_merge`: turns auto-merge off, as the merge dialog's Disable Auto-Merge
/// button does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_zed/disable_auto_merge", response = PullRequestActionResponse)]
#[serde(rename_all = "camelCase")]
pub struct DisableAutoMergeRequest {
    pub session_id: acp::SessionId,
    pub pull_request: PullRequestRef,
}

/// The answer to a pull request action that has nothing to report: it succeeded.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonRpcResponse)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestActionResponse {}

/// A device's request, handed to the foreground, where the Host's entities live.
pub(crate) enum DeviceRequest {
    ListSessions(
        acp::ListSessionsRequest,
        v1::Responder<acp::ListSessionsResponse>,
    ),
    LoadSession(
        acp::LoadSessionRequest,
        v1::Responder<acp::LoadSessionResponse>,
    ),
    CloseSession(
        acp::CloseSessionRequest,
        v1::Responder<acp::CloseSessionResponse>,
    ),
    ChangedFiles(ChangedFilesRequest, v1::Responder<ChangedFilesResponse>),
    Prompt(acp::PromptRequest, v1::Responder<acp::PromptResponse>),
    Cancel(acp::CancelNotification),
    Projects(v1::Responder<ProjectsResponse>),
    Agents(v1::Responder<AgentsResponse>),
    NewSession(
        acp::NewSessionRequest,
        v1::Responder<acp::NewSessionResponse>,
    ),
    SetConfigOption(
        acp::SetSessionConfigOptionRequest,
        v1::Responder<acp::SetSessionConfigOptionResponse>,
    ),
    PullRequests(v1::Responder<PullRequestsResponse>),
    PullRequestDiscussion(
        PullRequestDiscussionRequest,
        v1::Responder<PullRequestDiscussionResponse>,
    ),
    PullRequestChecks(
        PullRequestChecksRequest,
        v1::Responder<PullRequestChecksResponse>,
    ),
    DiscussionMessage(
        DiscussionMessageRequest,
        v1::Responder<AgentMessageResponse>,
    ),
    FixChecksMessage(FixChecksMessageRequest, v1::Responder<AgentMessageResponse>),
    ResolveReviewConversation(
        ResolveReviewConversationRequest,
        v1::Responder<PullRequestActionResponse>,
    ),
    ReplyToReviewConversation(
        ReplyToReviewConversationRequest,
        v1::Responder<PullRequestActionResponse>,
    ),
    SetWatch(SetWatchRequest, v1::Responder<SetWatchResponse>),
    SetWakeOnFailedChecks(
        SetWakeOnFailedChecksRequest,
        v1::Responder<PullRequestActionResponse>,
    ),
    MergeOptions(MergeOptionsRequest, v1::Responder<MergeOptionsResponse>),
    MergePullRequest(
        MergePullRequestRequest,
        v1::Responder<PullRequestActionResponse>,
    ),
    EnableAutoMerge(
        EnableAutoMergeRequest,
        v1::Responder<PullRequestActionResponse>,
    ),
    DisableAutoMerge(
        DisableAutoMergeRequest,
        v1::Responder<PullRequestActionResponse>,
    ),
}

impl DeviceRequest {
    fn reject(self) {
        let error =
            agent_client_protocol::Error::internal_error().data("the Host is shutting down");
        let result = match self {
            Self::ListSessions(_, responder) => responder.respond_with_error(error),
            Self::LoadSession(_, responder) => responder.respond_with_error(error),
            Self::CloseSession(_, responder) => responder.respond_with_error(error),
            Self::ChangedFiles(_, responder) => responder.respond_with_error(error),
            Self::Prompt(_, responder) => responder.respond_with_error(error),
            Self::Cancel(_) => Ok(()),
            Self::Projects(responder) => responder.respond_with_error(error),
            Self::Agents(responder) => responder.respond_with_error(error),
            Self::NewSession(_, responder) => responder.respond_with_error(error),
            Self::SetConfigOption(_, responder) => responder.respond_with_error(error),
            Self::PullRequests(responder) => responder.respond_with_error(error),
            Self::PullRequestDiscussion(_, responder) => responder.respond_with_error(error),
            Self::PullRequestChecks(_, responder) => responder.respond_with_error(error),
            Self::DiscussionMessage(_, responder) => responder.respond_with_error(error),
            Self::FixChecksMessage(_, responder) => responder.respond_with_error(error),
            Self::ResolveReviewConversation(_, responder) => responder.respond_with_error(error),
            Self::ReplyToReviewConversation(_, responder) => responder.respond_with_error(error),
            Self::SetWatch(_, responder) => responder.respond_with_error(error),
            Self::SetWakeOnFailedChecks(_, responder) => responder.respond_with_error(error),
            Self::MergeOptions(_, responder) => responder.respond_with_error(error),
            Self::MergePullRequest(_, responder) => responder.respond_with_error(error),
            Self::EnableAutoMerge(_, responder) => responder.respond_with_error(error),
            Self::DisableAutoMerge(_, responder) => responder.respond_with_error(error),
        };
        if let Err(error) = result {
            log::debug!("Couldn't reject a Paired Device request: {error:?}");
        }
    }
}

fn forward(requests: &mpsc::UnboundedSender<DeviceRequest>, request: DeviceRequest) {
    if let Err(error) = requests.unbounded_send(request) {
        error.into_inner().reject();
    }
}

/// How the Host introduces itself in its `initialize` response.
pub(crate) fn host_info(host_name: Option<String>, cx: &App) -> acp::Implementation {
    acp::Implementation::new("zed", AppVersion::global(cx).to_string()).title(host_name)
}

/// Answers one device's ACP requests until the connection closes. Requests that need the Host's
/// entities go to `requests`; `connection` receives the handle for sending notifications.
pub(crate) async fn serve(
    transport: impl ConnectTo<Agent> + 'static,
    host_info: acp::Implementation,
    requests: mpsc::UnboundedSender<DeviceRequest>,
    connection: oneshot::Sender<DeviceConnectionTo>,
) -> agent_client_protocol::Result<()> {
    Agent
        .v1()
        .name("zed-paired-device-host")
        .on_receive_request(
            async move |_request: acp::InitializeRequest, responder, _connection| {
                // Paired Devices run no tools themselves, so the Host ignores
                // their client capabilities.
                responder.respond(
                    acp::InitializeResponse::new(ProtocolVersion::V1)
                        .agent_capabilities(
                            acp::AgentCapabilities::new()
                                .load_session(true)
                                .session_capabilities(
                                    acp::SessionCapabilities::new()
                                        .list(acp::SessionListCapabilities::new())
                                        .close(acp::SessionCloseCapabilities::new()),
                                ),
                        )
                        .agent_info(host_info.clone()),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let requests = requests.clone();
                async move |request: acp::ListSessionsRequest, responder, _connection| {
                    forward(&requests, DeviceRequest::ListSessions(request, responder));
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let requests = requests.clone();
                async move |request: acp::LoadSessionRequest, responder, _connection| {
                    forward(&requests, DeviceRequest::LoadSession(request, responder));
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let requests = requests.clone();
                async move |request: acp::CloseSessionRequest, responder, _connection| {
                    forward(&requests, DeviceRequest::CloseSession(request, responder));
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let requests = requests.clone();
                async move |request: ChangedFilesRequest, responder, _connection| {
                    forward(&requests, DeviceRequest::ChangedFiles(request, responder));
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let requests = requests.clone();
                async move |request: acp::PromptRequest, responder, _connection| {
                    forward(&requests, DeviceRequest::Prompt(request, responder));
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let requests = requests.clone();
                async move |_request: ProjectsRequest, responder, _connection| {
                    forward(&requests, DeviceRequest::Projects(responder));
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let requests = requests.clone();
                async move |_request: AgentsRequest, responder, _connection| {
                    forward(&requests, DeviceRequest::Agents(responder));
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let requests = requests.clone();
                async move |request: acp::NewSessionRequest, responder, _connection| {
                    forward(&requests, DeviceRequest::NewSession(request, responder));
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let requests = requests.clone();
                async move |request: acp::SetSessionConfigOptionRequest, responder, _connection| {
                    forward(
                        &requests,
                        DeviceRequest::SetConfigOption(request, responder),
                    );
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let requests = requests.clone();
                async move |_request: PullRequestsRequest, responder, _connection| {
                    forward(&requests, DeviceRequest::PullRequests(responder));
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let requests = requests.clone();
                async move |request: PullRequestDiscussionRequest, responder, _connection| {
                    forward(
                        &requests,
                        DeviceRequest::PullRequestDiscussion(request, responder),
                    );
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let requests = requests.clone();
                async move |request: PullRequestChecksRequest, responder, _connection| {
                    forward(
                        &requests,
                        DeviceRequest::PullRequestChecks(request, responder),
                    );
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let requests = requests.clone();
                async move |request: DiscussionMessageRequest, responder, _connection| {
                    forward(
                        &requests,
                        DeviceRequest::DiscussionMessage(request, responder),
                    );
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let requests = requests.clone();
                async move |request: FixChecksMessageRequest, responder, _connection| {
                    forward(
                        &requests,
                        DeviceRequest::FixChecksMessage(request, responder),
                    );
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let requests = requests.clone();
                async move |request: ResolveReviewConversationRequest, responder, _connection| {
                    forward(
                        &requests,
                        DeviceRequest::ResolveReviewConversation(request, responder),
                    );
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let requests = requests.clone();
                async move |request: ReplyToReviewConversationRequest, responder, _connection| {
                    forward(
                        &requests,
                        DeviceRequest::ReplyToReviewConversation(request, responder),
                    );
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let requests = requests.clone();
                async move |request: SetWatchRequest, responder, _connection| {
                    forward(&requests, DeviceRequest::SetWatch(request, responder));
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let requests = requests.clone();
                async move |request: SetWakeOnFailedChecksRequest, responder, _connection| {
                    forward(
                        &requests,
                        DeviceRequest::SetWakeOnFailedChecks(request, responder),
                    );
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let requests = requests.clone();
                async move |request: MergeOptionsRequest, responder, _connection| {
                    forward(&requests, DeviceRequest::MergeOptions(request, responder));
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let requests = requests.clone();
                async move |request: MergePullRequestRequest, responder, _connection| {
                    forward(
                        &requests,
                        DeviceRequest::MergePullRequest(request, responder),
                    );
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let requests = requests.clone();
                async move |request: EnableAutoMergeRequest, responder, _connection| {
                    forward(
                        &requests,
                        DeviceRequest::EnableAutoMerge(request, responder),
                    );
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let requests = requests.clone();
                async move |request: DisableAutoMergeRequest, responder, _connection| {
                    forward(
                        &requests,
                        DeviceRequest::DisableAutoMerge(request, responder),
                    );
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |notification: acp::CancelNotification, _connection| {
                forward(&requests, DeviceRequest::Cancel(notification));
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_with(transport, async move |device: DeviceConnectionTo| {
            if connection.send(device.clone()).is_err() {
                log::debug!("The Host stopped serving a Paired Device before it connected");
            }
            device.into_raw().incoming_closed().await;
            Ok(())
        })
        .await
}
