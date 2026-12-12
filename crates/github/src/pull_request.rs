use std::path::PathBuf;

use agent_ui::ThreadId;
use chrono::{DateTime, Utc};
use gpui::SharedString;
use zed_actions::github::OpenPullRequest;

/// A repository on a GitHub host, such as `github.com/zed-industries/zed`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GitHubRepository {
    /// The host name, such as `github.com` or a GitHub Enterprise host.
    pub host: SharedString,
    pub owner: SharedString,
    pub name: SharedString,
}

impl GitHubRepository {
    pub fn new(
        host: impl Into<SharedString>,
        owner: impl Into<SharedString>,
        name: impl Into<SharedString>,
    ) -> Self {
        Self {
            host: host.into(),
            owner: owner.into(),
            name: name.into(),
        }
    }

    /// Returns whether both refer to the same repository. GitHub compares
    /// host, owner and name case-insensitively.
    pub fn same_as(&self, other: &Self) -> bool {
        self.host.eq_ignore_ascii_case(&other.host)
            && self.owner.eq_ignore_ascii_case(&other.owner)
            && self.name.eq_ignore_ascii_case(&other.name)
    }
}

/// Identifies a pull request: the repository it targets and its number.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PullRequestKey {
    pub repository: GitHubRepository,
    pub number: u64,
}

impl PullRequestKey {
    /// The action that opens this pull request's tab.
    pub fn open_action(&self) -> OpenPullRequest {
        OpenPullRequest {
            host: self.repository.host.clone(),
            owner: self.repository.owner.clone(),
            name: self.repository.name.clone(),
            number: self.number,
        }
    }
}

impl From<&OpenPullRequest> for PullRequestKey {
    fn from(action: &OpenPullRequest) -> Self {
        Self {
            repository: GitHubRepository::new(
                action.host.to_lowercase(),
                action.owner.clone(),
                action.name.clone(),
            ),
            number: action.number,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PullRequestState {
    Draft,
    Open,
    Merged,
    Closed,
}

impl PullRequestState {
    /// Whether the pull request can still change: open or draft.
    pub fn is_open(self) -> bool {
        matches!(self, Self::Draft | Self::Open)
    }
}

/// The rollup of every check and commit status on the pull request's head commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChecksStatus {
    Pending,
    Passing,
    Failing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewDecision {
    Approved,
    ChangesRequested,
    ReviewRequired,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mergeability {
    Mergeable,
    Conflicting,
    /// GitHub hasn't computed it yet, or the pull request is closed.
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullRequest {
    pub key: PullRequestKey,
    pub title: SharedString,
    /// The description, in GitHub-flavored Markdown, written on GitHub.
    pub body: SharedString,
    pub url: SharedString,
    pub state: PullRequestState,
    /// `None` when the head commit has no checks.
    pub checks: Option<ChecksStatus>,
    /// `None` when the repository doesn't require reviews and nobody reviewed.
    pub review_decision: Option<ReviewDecision>,
    pub mergeability: Mergeability,
    /// How many of its Review Conversations are unresolved, outdated ones included, as on GitHub.
    pub unresolved_review_conversations: usize,
    pub head_ref_name: SharedString,
    pub head_sha: SharedString,
    /// The repository the pull request's branch lives in. `None` when it was deleted.
    pub head_repository: Option<GitHubRepository>,
    /// When it was merged or closed. `None` while it is open.
    pub closed_at: Option<DateTime<Utc>>,
}

impl PullRequest {
    /// Whether it was merged or closed after `time`, such as after a Thread was created.
    pub fn finished_after(&self, time: DateTime<Utc>) -> bool {
        !self.state.is_open() && self.closed_at.is_some_and(|closed_at| closed_at > time)
    }
}

/// How a **Linked Pull Request** got linked to its Thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkSource {
    /// The pull request was created from Zed.
    CreatedInZed,
    /// A search by the Thread Branch found it open.
    Discovered,
    /// The user linked it. It is never dropped automatically.
    SetByHand,
}

/// A Thread's pull request in one of its repository folders.
#[derive(Clone, Debug, PartialEq)]
pub struct LinkedPullRequest {
    pub folder: PathBuf,
    /// `None` for a folder with a link but no Thread Branch.
    pub thread_branch: Option<SharedString>,
    pub pull_request: PullRequest,
    /// `None` when the pull request is shown without being linked: a merged
    /// or closed one that the Thread Branch's tip is part of.
    pub link_source: Option<LinkSource>,
    /// Whether it was merged or closed after the Thread was created.
    pub is_finished: bool,
}

/// A Thread that a pull request is the Linked Pull Request of.
#[derive(Clone, Debug, PartialEq)]
pub struct LinkedThread {
    pub thread_id: ThreadId,
    pub title: SharedString,
    pub folder: PathBuf,
}

/// What the pull request store knows about a repository's checked-out branch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum BranchPullRequest {
    /// Nothing is looked up: the integration is off, no branch is checked out,
    /// it is the default branch, or the push remote isn't on GitHub.
    #[default]
    NotApplicable,
    /// The push remote is on GitHub, but no token was found for its host on this computer.
    MissingToken {
        host: SharedString,
    },
    /// The first lookup for this branch hasn't finished.
    Loading,
    /// GitHub has no pull request for this branch, or only old ones that don't contain its tip.
    NoPullRequest,
    PullRequest(PullRequest),
}

impl BranchPullRequest {
    pub fn pull_request(&self) -> Option<&PullRequest> {
        match self {
            Self::PullRequest(pull_request) => Some(pull_request),
            _ => None,
        }
    }
}
