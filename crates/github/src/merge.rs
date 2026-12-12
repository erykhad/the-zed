//! Merging a pull request from Zed: the methods a repository allows,
//! auto-merge, and deleting the remote branch afterwards.

use anyhow::Context as _;
use gpui::SharedString;
use http_client::{Method, StatusCode};
use serde::Deserialize;
use serde_json::json;

use crate::client::Client;
use crate::pull_request::{GitHubRepository, PullRequestKey, PullRequestState};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MergeMethod {
    Merge,
    Squash,
    Rebase,
}

impl MergeMethod {
    /// In the order GitHub lists them.
    pub const ALL: [Self; 3] = [Self::Merge, Self::Squash, Self::Rebase];

    pub fn label(self) -> &'static str {
        match self {
            Self::Merge => "Create a merge commit",
            Self::Squash => "Squash and merge",
            Self::Rebase => "Rebase and merge",
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Squash => "squash",
            Self::Rebase => "rebase",
        }
    }

    /// Reads `merge`, `squash` or `rebase`, in any case, as GitHub's REST
    /// and GraphQL APIs and the database spell them.
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|method| method.name().eq_ignore_ascii_case(name))
    }
}

/// Why a pull request can't be merged right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeBlocker {
    NotOpen(PullRequestState),
    Draft,
    Conflicts,
    /// The base branch requires the branch to be up to date first.
    Behind,
    /// Required checks haven't finished. The only blocker auto-merge waits out.
    PendingChecks,
    FailingChecks,
    ChangesRequested,
    ReviewRequired,
    /// Another rule of the base branch, such as required signatures.
    Rules,
}

impl MergeBlocker {
    pub fn description(self) -> &'static str {
        match self {
            Self::NotOpen(PullRequestState::Merged) => "The pull request is already merged.",
            Self::NotOpen(_) => "The pull request is closed.",
            Self::Draft => "The pull request is a draft.",
            Self::Conflicts => "The pull request has conflicts with its base branch.",
            Self::Behind => "The branch must be updated with its base branch first.",
            Self::PendingChecks => "Waiting for required checks.",
            Self::FailingChecks => "Required checks are failing.",
            Self::ChangesRequested => "A reviewer requested changes.",
            Self::ReviewRequired => "An approving review is required.",
            Self::Rules => "The base branch's rules block the merge.",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoMerge {
    Unavailable,
    /// The merge is blocked only by pending checks, and the token may enable auto-merge.
    Available,
    /// GitHub merges the pull request once its checks pass.
    Enabled {
        method: Option<MergeMethod>,
        can_disable: bool,
    },
}

/// How a pull request can be merged, read from GitHub when the merge dialog opens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeOptions {
    pub key: PullRequestKey,
    pub(crate) pull_request_id: String,
    /// The methods the repository allows, in GitHub's order.
    pub allowed_methods: Vec<MergeMethod>,
    /// The method last used in Zed for this repository when it's still
    /// allowed, else the first allowed one.
    pub default_method: Option<MergeMethod>,
    pub blocker: Option<MergeBlocker>,
    pub auto_merge: AutoMerge,
    /// The pull request's branch, `None` when its repository was deleted.
    pub head_branch: Option<(GitHubRepository, SharedString)>,
    /// GitHub deletes the branch itself after a merge.
    pub deletes_branch_on_merge: bool,
}

/// What the merge dialog does to a pull request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MergeAction {
    /// Merges now, only if the head is still `expected_head_sha`: the head the user looked at.
    Merge {
        method: MergeMethod,
        expected_head_sha: SharedString,
    },
    EnableAutoMerge {
        method: MergeMethod,
        expected_head_sha: SharedString,
    },
    DisableAutoMerge,
}

impl MergeOptions {
    /// Refuses what the merge dialog doesn't offer. Merging and enabling auto-merge with
    /// `unpushed` commits need the user's confirmation.
    pub fn check(
        &self,
        action: &MergeAction,
        unpushed: Option<&UnpushedCommits>,
        unpushed_confirmed: bool,
    ) -> Result<(), MergeError> {
        let method = match action {
            MergeAction::Merge { method, .. } => {
                if let Some(blocker) = self.blocker {
                    return Err(MergeError::Blocked(blocker));
                }
                method
            }
            MergeAction::EnableAutoMerge { method, .. } => {
                if self.auto_merge != AutoMerge::Available {
                    return Err(MergeError::AutoMergeUnavailable);
                }
                method
            }
            MergeAction::DisableAutoMerge => {
                return match self.auto_merge {
                    AutoMerge::Enabled {
                        can_disable: true, ..
                    } => Ok(()),
                    AutoMerge::Enabled {
                        can_disable: false, ..
                    } => Err(MergeError::NoPermission),
                    AutoMerge::Unavailable | AutoMerge::Available => Err(MergeError::AutoMergeOff),
                };
            }
        };
        if !self.allowed_methods.contains(method) {
            return Err(MergeError::MethodNotAllowed(*method));
        }
        match unpushed {
            Some(unpushed) if !unpushed_confirmed => {
                Err(MergeError::UnpushedCommits(unpushed.clone()))
            }
            _ => Ok(()),
        }
    }
}

/// Local commits on a branch that the pull request doesn't have.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnpushedCommits {
    pub branch: SharedString,
    /// `None` when the branch has no upstream to count against.
    pub count: Option<u32>,
}

impl UnpushedCommits {
    pub fn label(&self) -> String {
        match self.count {
            Some(1) => "1 commit not pushed".to_string(),
            Some(count) => format!("{count} commits not pushed"),
            None => "Commits not pushed".to_string(),
        }
    }
}

/// Why merging, auto-merge or deleting the branch failed, worded for the merge dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MergeError {
    MissingToken(SharedString),
    /// Commits were pushed to the pull request after Zed loaded it.
    HeadMoved,
    /// GitHub refused to merge, with its reason.
    NotMergeable(String),
    NoPermission,
    NotFound,
    Other(String),
    /// The repository doesn't allow the method.
    MethodNotAllowed(MergeMethod),
    Blocked(MergeBlocker),
    /// The user didn't confirm merging without these commits.
    UnpushedCommits(UnpushedCommits),
    AutoMergeUnavailable,
    AutoMergeOff,
}

impl std::fmt::Display for MergeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingToken(host) => write!(
                formatter,
                "No GitHub token for {host} was found on this computer. Sign in to {host} first."
            ),
            Self::HeadMoved => write!(
                formatter,
                "New commits were pushed to the pull request after Zed loaded it. \
                 Review them and try again."
            ),
            Self::NotMergeable(reason) if reason.is_empty() => {
                write!(formatter, "GitHub couldn't merge the pull request.")
            }
            Self::NotMergeable(reason) => {
                write!(
                    formatter,
                    "GitHub couldn't merge the pull request: {reason}"
                )
            }
            Self::NoPermission => write!(
                formatter,
                "Your token isn't allowed to do this in the repository."
            ),
            Self::NotFound => write!(
                formatter,
                "GitHub didn't find it, or your token can't see the repository."
            ),
            Self::Other(error) => write!(formatter, "{error}"),
            Self::MethodNotAllowed(method) => write!(
                formatter,
                "The repository doesn't allow \"{}\".",
                method.label()
            ),
            Self::Blocked(blocker) => write!(formatter, "{}", blocker.description()),
            Self::UnpushedCommits(unpushed) => write!(
                formatter,
                "{} on {}. The pull request doesn't have them. Confirm merging without them.",
                unpushed.label(),
                unpushed.branch
            ),
            Self::AutoMergeUnavailable => write!(
                formatter,
                "Auto-merge isn't available: GitHub offers it only while required checks are \
                 pending."
            ),
            Self::AutoMergeOff => write!(formatter, "Auto-merge isn't on for this pull request."),
        }
    }
}

impl std::error::Error for MergeError {}

/// The merge state GitHub reports, before the last used method is applied.
pub(crate) struct LoadedMergeOptions {
    pub pull_request_id: String,
    pub allowed_methods: Vec<MergeMethod>,
    pub blocker: Option<MergeBlocker>,
    pub auto_merge: AutoMerge,
    pub head_branch: Option<(GitHubRepository, SharedString)>,
    pub deletes_branch_on_merge: bool,
}

const MERGE_OPTIONS_QUERY: &str = "
query PullRequestMergeOptions($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    mergeCommitAllowed
    squashMergeAllowed
    rebaseMergeAllowed
    deleteBranchOnMerge
    pullRequest(number: $number) {
      id
      state
      isDraft
      headRefName
      headRepository { name owner { login } }
      mergeable
      mergeStateStatus
      reviewDecision
      viewerCanEnableAutoMerge
      viewerCanDisableAutoMerge
      autoMergeRequest { mergeMethod }
      commits(last: 1) { nodes { commit { statusCheckRollup { state } } } }
    }
  }
}
";

const ENABLE_AUTO_MERGE_MUTATION: &str = "
mutation EnablePullRequestAutoMerge($pullRequestId: ID!, $mergeMethod: PullRequestMergeMethod!, $expectedHeadOid: GitObjectID!) {
  enablePullRequestAutoMerge(input: {pullRequestId: $pullRequestId, mergeMethod: $mergeMethod, expectedHeadOid: $expectedHeadOid}) {
    clientMutationId
  }
}
";

const DISABLE_AUTO_MERGE_MUTATION: &str = "
mutation DisablePullRequestAutoMerge($pullRequestId: ID!) {
  disablePullRequestAutoMerge(input: {pullRequestId: $pullRequestId}) {
    clientMutationId
  }
}
";

#[derive(Deserialize)]
struct GraphQlResponse<T> {
    data: Option<T>,
    #[serde(default)]
    errors: Vec<GraphQlError>,
}

#[derive(Deserialize)]
struct GraphQlError {
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    message: String,
}

#[derive(Deserialize)]
struct MergeOptionsData {
    repository: Option<MergeOptionsRepositoryNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MergeOptionsRepositoryNode {
    merge_commit_allowed: bool,
    squash_merge_allowed: bool,
    rebase_merge_allowed: bool,
    #[serde(default)]
    delete_branch_on_merge: bool,
    pull_request: Option<MergeOptionsPullRequestNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MergeOptionsPullRequestNode {
    id: String,
    state: String,
    is_draft: bool,
    head_ref_name: String,
    head_repository: Option<HeadRepositoryNode>,
    mergeable: String,
    merge_state_status: String,
    review_decision: Option<String>,
    viewer_can_enable_auto_merge: bool,
    viewer_can_disable_auto_merge: bool,
    auto_merge_request: Option<AutoMergeRequestNode>,
    commits: CommitConnection,
}

#[derive(Deserialize)]
struct HeadRepositoryNode {
    name: String,
    owner: OwnerNode,
}

#[derive(Deserialize)]
struct OwnerNode {
    login: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AutoMergeRequestNode {
    merge_method: Option<String>,
}

#[derive(Deserialize)]
struct CommitConnection {
    nodes: Vec<Option<CommitNode>>,
}

#[derive(Deserialize)]
struct CommitNode {
    commit: CommitFields,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CommitFields {
    status_check_rollup: Option<StatusCheckRollup>,
}

#[derive(Deserialize)]
struct StatusCheckRollup {
    state: String,
}

#[derive(Deserialize)]
struct RestMessage {
    #[serde(default)]
    message: String,
}

fn rest_message(body: &[u8]) -> String {
    serde_json::from_slice::<RestMessage>(body)
        .map(|error| error.message)
        .unwrap_or_else(|_| String::from_utf8_lossy(body).into_owned())
}

fn other_error(error: anyhow::Error) -> MergeError {
    MergeError::Other(format!("{error:#}"))
}

impl MergeOptionsPullRequestNode {
    fn blocker(&self) -> Option<MergeBlocker> {
        match self.state.as_str() {
            "MERGED" => return Some(MergeBlocker::NotOpen(PullRequestState::Merged)),
            "CLOSED" => return Some(MergeBlocker::NotOpen(PullRequestState::Closed)),
            _ => {}
        }
        if self.is_draft || self.merge_state_status == "DRAFT" {
            return Some(MergeBlocker::Draft);
        }
        if self.mergeable == "CONFLICTING" || self.merge_state_status == "DIRTY" {
            return Some(MergeBlocker::Conflicts);
        }
        match self.merge_state_status.as_str() {
            "BEHIND" => Some(MergeBlocker::Behind),
            "BLOCKED" => {
                let checks = self
                    .commits
                    .nodes
                    .iter()
                    .flatten()
                    .next()
                    .and_then(|node| node.commit.status_check_rollup.as_ref())
                    .map(|rollup| rollup.state.as_str());
                Some(match (self.review_decision.as_deref(), checks) {
                    (Some("CHANGES_REQUESTED"), _) => MergeBlocker::ChangesRequested,
                    (Some("REVIEW_REQUIRED"), _) => MergeBlocker::ReviewRequired,
                    (_, Some("FAILURE" | "ERROR")) => MergeBlocker::FailingChecks,
                    (_, Some("PENDING" | "EXPECTED")) => MergeBlocker::PendingChecks,
                    _ => MergeBlocker::Rules,
                })
            }
            // Clean, unstable (failing checks that aren't required), hooks,
            // or not computed yet: GitHub decides when the merge is sent.
            _ => None,
        }
    }
}

impl Client {
    pub(crate) async fn merge_options(
        &self,
        key: &PullRequestKey,
        token: &str,
    ) -> Result<LoadedMergeOptions, MergeError> {
        let data: MergeOptionsData = self
            .graphql_with_errors(
                &key.repository.host,
                token,
                MERGE_OPTIONS_QUERY,
                json!({
                    "owner": key.repository.owner,
                    "name": key.repository.name,
                    "number": key.number,
                }),
            )
            .await?;
        let repository = data.repository.ok_or(MergeError::NotFound)?;
        let pull_request = repository
            .pull_request
            .as_ref()
            .ok_or(MergeError::NotFound)?;
        let allowed_methods = [
            (MergeMethod::Merge, repository.merge_commit_allowed),
            (MergeMethod::Squash, repository.squash_merge_allowed),
            (MergeMethod::Rebase, repository.rebase_merge_allowed),
        ]
        .into_iter()
        .filter_map(|(method, allowed)| allowed.then_some(method))
        .collect();
        let blocker = pull_request.blocker();
        let auto_merge = match &pull_request.auto_merge_request {
            Some(request) => AutoMerge::Enabled {
                method: request
                    .merge_method
                    .as_deref()
                    .and_then(MergeMethod::from_name),
                can_disable: pull_request.viewer_can_disable_auto_merge,
            },
            None if blocker == Some(MergeBlocker::PendingChecks)
                && pull_request.viewer_can_enable_auto_merge =>
            {
                AutoMerge::Available
            }
            None => AutoMerge::Unavailable,
        };
        Ok(LoadedMergeOptions {
            pull_request_id: pull_request.id.clone(),
            allowed_methods,
            blocker,
            auto_merge,
            head_branch: pull_request.head_repository.as_ref().map(|head| {
                (
                    GitHubRepository::new(
                        key.repository.host.clone(),
                        head.owner.login.clone(),
                        head.name.clone(),
                    ),
                    SharedString::from(pull_request.head_ref_name.clone()),
                )
            }),
            deletes_branch_on_merge: repository.delete_branch_on_merge,
        })
    }

    /// Merges the pull request if its head is still `expected_head_sha`.
    pub(crate) async fn merge(
        &self,
        key: &PullRequestKey,
        method: MergeMethod,
        expected_head_sha: &str,
        token: &str,
    ) -> Result<(), MergeError> {
        let body = serde_json::to_vec(&json!({
            "merge_method": method.name(),
            "sha": expected_head_sha,
        }))
        .map_err(|error| MergeError::Other(error.to_string()))?;
        let path = format!(
            "repos/{}/{}/pulls/{}/merge",
            key.repository.owner, key.repository.name, key.number
        );
        let response = self
            .send(&key.repository.host, token, Method::PUT, &path, Some(body))
            .await
            .map_err(other_error)?;
        match response.status {
            status if status.is_success() => Ok(()),
            StatusCode::CONFLICT => Err(MergeError::HeadMoved),
            StatusCode::METHOD_NOT_ALLOWED | StatusCode::UNPROCESSABLE_ENTITY => {
                Err(MergeError::NotMergeable(rest_message(&response.body)))
            }
            StatusCode::FORBIDDEN => Err(MergeError::NoPermission),
            StatusCode::NOT_FOUND => Err(MergeError::NotFound),
            status => Err(MergeError::Other(format!(
                "GitHub returned {status}: {}",
                rest_message(&response.body)
            ))),
        }
    }

    pub(crate) async fn enable_auto_merge(
        &self,
        host: &SharedString,
        pull_request_id: &str,
        method: MergeMethod,
        expected_head_sha: &str,
        token: &str,
    ) -> Result<(), MergeError> {
        self.graphql_with_errors::<serde_json::Value>(
            host,
            token,
            ENABLE_AUTO_MERGE_MUTATION,
            json!({
                "pullRequestId": pull_request_id,
                "mergeMethod": method.name().to_uppercase(),
                "expectedHeadOid": expected_head_sha,
            }),
        )
        .await
        .map(|_| ())
    }

    pub(crate) async fn disable_auto_merge(
        &self,
        host: &SharedString,
        pull_request_id: &str,
        token: &str,
    ) -> Result<(), MergeError> {
        self.graphql_with_errors::<serde_json::Value>(
            host,
            token,
            DISABLE_AUTO_MERGE_MUTATION,
            json!({ "pullRequestId": pull_request_id }),
        )
        .await
        .map(|_| ())
    }

    /// Deletes `branch` in `repository`. A branch that is already gone counts as deleted.
    pub(crate) async fn delete_branch(
        &self,
        repository: &GitHubRepository,
        branch: &str,
        token: &str,
    ) -> Result<(), MergeError> {
        let path = format!(
            "repos/{}/{}/git/refs/heads/{branch}",
            repository.owner, repository.name
        );
        let response = self
            .send(&repository.host, token, Method::DELETE, &path, None)
            .await
            .map_err(other_error)?;
        match response.status {
            status if status.is_success() => Ok(()),
            StatusCode::UNPROCESSABLE_ENTITY => Ok(()),
            StatusCode::FORBIDDEN => Err(MergeError::NoPermission),
            StatusCode::NOT_FOUND => Err(MergeError::NotFound),
            status => Err(MergeError::Other(format!(
                "GitHub returned {status}: {}",
                rest_message(&response.body)
            ))),
        }
    }

    /// Sends a GraphQL request, mapping GitHub's error types to [`MergeError`].
    async fn graphql_with_errors<T: for<'de> Deserialize<'de>>(
        &self,
        host: &SharedString,
        token: &str,
        query: &str,
        variables: serde_json::Value,
    ) -> Result<T, MergeError> {
        let body = serde_json::to_vec(&json!({ "query": query, "variables": variables }))
            .map_err(|error| MergeError::Other(error.to_string()))?;
        let response = self
            .send(host, token, Method::POST, "graphql", Some(body))
            .await
            .map_err(other_error)?;
        if !response.status.is_success() {
            return Err(MergeError::Other(format!(
                "GitHub request to {host} failed with {}: {}",
                response.status,
                rest_message(&response.body)
            )));
        }
        let response: GraphQlResponse<T> = serde_json::from_slice(&response.body)
            .with_context(|| format!("failed to parse GitHub's response from {host}"))
            .map_err(other_error)?;
        if let Some(error) = response.errors.first() {
            return Err(match error.kind.as_deref() {
                Some("FORBIDDEN") => MergeError::NoPermission,
                Some("NOT_FOUND") => MergeError::NotFound,
                _ => MergeError::NotMergeable(
                    response
                        .errors
                        .iter()
                        .map(|error| error.message.as_str())
                        .collect::<Vec<_>>()
                        .join(" "),
                ),
            });
        }
        response
            .data
            .ok_or_else(|| MergeError::Other(format!("GitHub sent no data from {host}")))
    }
}
