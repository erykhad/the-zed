use std::ops::RangeInclusive;
use std::path::PathBuf;

use agent_ui::ThreadId;
use chrono::{DateTime, Utc};
use gpui::SharedString;
use http_client::Url;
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

impl PullRequestKey {
    /// Reads a pull request the user typed: its URL, such as
    /// `https://github.com/owner/repo/pull/12`, or `owner/repo#12`, which is
    /// taken to be on `default_host`.
    pub fn parse(input: &str, default_host: &str) -> anyhow::Result<Self> {
        let input = input.trim();
        let invalid = || {
            anyhow::anyhow!(
                "\"{input}\" is not a pull request. Enter its URL or owner/repo#number."
            )
        };
        let parse_number = |number: &str| {
            number
                .parse::<u64>()
                .ok()
                .filter(|number| *number > 0)
                .ok_or_else(invalid)
        };
        if input.contains("/pull/") {
            let url = if input.contains("://") {
                Url::parse(input)
            } else {
                Url::parse(&format!("https://{input}"))
            }
            .map_err(|_| invalid())?;
            let host = url.host_str().ok_or_else(invalid)?.to_lowercase();
            let segments = url
                .path_segments()
                .ok_or_else(invalid)?
                .collect::<Vec<_>>();
            let [owner, name, "pull", number, ..] = segments.as_slice() else {
                return Err(invalid());
            };
            if owner.is_empty() || name.is_empty() {
                return Err(invalid());
            }
            return Ok(Self {
                repository: GitHubRepository::new(host, owner.to_string(), name.to_string()),
                number: parse_number(number)?,
            });
        }
        let (repository, number) = input.split_once('#').ok_or_else(invalid)?;
        let (owner, name) = repository.split_once('/').ok_or_else(invalid)?;
        let (owner, name) = (owner.trim(), name.trim());
        if owner.is_empty() || name.is_empty() || name.contains('/') {
            return Err(invalid());
        }
        Ok(Self {
            repository: GitHubRepository::new(
                default_host.to_lowercase(),
                owner.to_string(),
                name.to_string(),
            ),
            number: parse_number(number.trim())?,
        })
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

/// A Thread repository folder that a pull request can be linked to by hand.
#[derive(Clone, Debug, PartialEq)]
pub struct LinkFolder {
    pub folder: PathBuf,
    /// The GitHub repository its Thread Branch's pull requests are looked up
    /// in, once known.
    pub repository: Option<GitHubRepository>,
}

/// An open pull request offered when linking one by hand.
#[derive(Clone, Debug, PartialEq)]
pub struct PullRequestChoice {
    pub key: PullRequestKey,
    pub title: SharedString,
    pub head_ref_name: SharedString,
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

/// The discussion on a pull request: its **Review Conversations** and **PR Comments**.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PullRequestDiscussion {
    /// In the order GitHub returns them, oldest first.
    pub review_conversations: Vec<ReviewConversation>,
    /// Oldest first.
    pub pr_comments: Vec<Comment>,
}

impl PullRequestDiscussion {
    /// The Review Conversations grouped by file. Files with unresolved ones
    /// come first, then by path. In a file, unresolved ones come before
    /// resolved ones, current ones before outdated ones, then by line.
    pub fn review_conversations_by_file(&self) -> Vec<ReviewConversationFile> {
        let mut files = Vec::<ReviewConversationFile>::new();
        for conversation in &self.review_conversations {
            match files
                .iter_mut()
                .find(|file| file.path == conversation.path)
            {
                Some(file) => file.review_conversations.push(conversation.clone()),
                None => files.push(ReviewConversationFile {
                    path: conversation.path.clone(),
                    review_conversations: vec![conversation.clone()],
                }),
            }
        }
        for file in &mut files {
            // A stable sort keeps conversations on the same line in GitHub's order.
            file.review_conversations.sort_by_key(|conversation| {
                (
                    conversation.is_resolved,
                    conversation.is_outdated,
                    conversation.lines.as_ref().map(|lines| *lines.start()),
                )
            });
        }
        files.sort_by(|a, b| {
            b.unresolved_count()
                .min(1)
                .cmp(&a.unresolved_count().min(1))
                .then_with(|| a.path.cmp(&b.path))
        });
        files
    }

    pub fn unresolved_count(&self) -> usize {
        self.review_conversations
            .iter()
            .filter(|conversation| !conversation.is_resolved)
            .count()
    }
}

/// The Review Conversations on one file.
#[derive(Clone, Debug, PartialEq)]
pub struct ReviewConversationFile {
    pub path: SharedString,
    pub review_conversations: Vec<ReviewConversation>,
}

impl ReviewConversationFile {
    pub fn unresolved_count(&self) -> usize {
        self.review_conversations
            .iter()
            .filter(|conversation| !conversation.is_resolved)
            .count()
    }
}

/// A **Review Conversation**: comments anchored to lines of a file in the
/// pull request's diff, which can be resolved.
#[derive(Clone, Debug, PartialEq)]
pub struct ReviewConversation {
    /// GitHub's node ID, which replies and resolving use.
    pub id: SharedString,
    /// The file's path in the repository.
    pub path: SharedString,
    /// The 1-based lines it is on, in the file as of the pull request's head.
    /// For an outdated one, the lines it was left on. `None` when it is on
    /// the whole file.
    pub lines: Option<RangeInclusive<u32>>,
    /// Whether it is on the old side of the diff, on removed lines.
    pub on_old_side: bool,
    pub is_resolved: bool,
    /// Whether the lines it was left on changed since.
    pub is_outdated: bool,
    /// Who resolved it, while it is resolved.
    pub resolved_by: Option<SharedString>,
    pub can_reply: bool,
    pub can_resolve: bool,
    pub can_unresolve: bool,
    /// The diff hunk it was left on, as of the first comment.
    pub diff_hunk: SharedString,
    pub comments: Vec<Comment>,
}

/// A comment in a Review Conversation, or a **PR Comment**.
#[derive(Clone, Debug, PartialEq)]
pub struct Comment {
    pub id: SharedString,
    /// The author's login. `ghost` for a deleted account, as on GitHub.
    pub author: SharedString,
    /// In GitHub-flavored Markdown.
    pub body: SharedString,
    pub created_at: Option<DateTime<Utc>>,
    /// When it became visible to others. A comment in a review is published
    /// when the review is submitted, which can be long after it was written.
    /// `None` while its review is pending.
    pub published_at: Option<DateTime<Utc>>,
    pub url: SharedString,
}

/// A repository the Create PR dialog can open a pull request in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullRequestTarget {
    pub repository: GitHubRepository,
    /// The base the dialog starts with.
    pub default_branch: Option<SharedString>,
    /// The branches the dialog offers as the base: the default branch first,
    /// then the others by most recent commit, at most 100.
    pub branches: Vec<SharedString>,
    /// The head to send: the branch name in the push remote's own repository,
    /// `owner:branch` in its fork parent.
    pub head: SharedString,
    /// Whether this is the fork parent of the push remote's repository.
    pub is_fork_parent: bool,
}

/// What the Create PR dialog starts with for a repository's checked-out branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullRequestDefaults {
    pub branch: SharedString,
    /// Whether Create pushes the branch first, because it has no upstream.
    pub needs_push: bool,
    /// The push remote's repository first, then its fork parent.
    pub targets: Vec<PullRequestTarget>,
    /// The body from the repository's pull request template.
    pub template: Option<String>,
}

/// A pull request to open from the Create PR dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewPullRequest {
    pub target: GitHubRepository,
    /// `branch`, or `owner:branch` for a pull request into the fork parent.
    pub head: SharedString,
    pub base: SharedString,
    pub title: String,
    pub body: String,
    pub draft: bool,
}

/// Why a pull request couldn't be created, worded for the Create PR dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CreatePullRequestError {
    /// No token was found for the host on this computer.
    MissingToken(SharedString),
    /// The branch couldn't be pushed.
    Push(String),
    /// GitHub rejected the request, such as for a missing title, an unknown
    /// base, or a pull request that already exists.
    Invalid(Vec<String>),
    /// The token may not create pull requests in the repository.
    NoPermission(GitHubRepository),
    /// The repository doesn't exist or isn't visible with the token.
    NotFound(GitHubRepository),
    Other(String),
}

impl std::fmt::Display for CreatePullRequestError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingToken(host) => write!(
                formatter,
                "No GitHub token for {host} was found on this computer. Sign in to {host} first."
            ),
            Self::Push(error) => write!(formatter, "Couldn't push the branch: {error}"),
            Self::Invalid(messages) if messages.is_empty() => {
                write!(formatter, "GitHub rejected the pull request.")
            }
            Self::Invalid(messages) => write!(
                formatter,
                "GitHub rejected the pull request: {}",
                messages.join(" ")
            ),
            Self::NoPermission(repository) => write!(
                formatter,
                "Your token may not create pull requests in {}/{}.",
                repository.owner, repository.name
            ),
            Self::NotFound(repository) => write!(
                formatter,
                "{}/{} wasn't found on {}, or your token can't see it.",
                repository.owner, repository.name, repository.host
            ),
            Self::Other(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for CreatePullRequestError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(input: &str) -> Result<String, String> {
        PullRequestKey::parse(input, "github.com")
            .map(|key| {
                format!(
                    "{}/{}/{}#{}",
                    key.repository.host, key.repository.owner, key.repository.name, key.number
                )
            })
            .map_err(|error| error.to_string())
    }

    #[test]
    fn test_parse_pull_request_reference() {
        assert_eq!(
            parse("https://github.com/octo/app/pull/12"),
            Ok("github.com/octo/app#12".into())
        );
        assert_eq!(
            parse(" https://GitHub.example.com/octo/app/pull/7/files?w=1#top "),
            Ok("github.example.com/octo/app#7".into())
        );
        assert_eq!(
            parse("github.com/octo/app/pull/3"),
            Ok("github.com/octo/app#3".into())
        );
        assert_eq!(parse("octo/app#42"), Ok("github.com/octo/app#42".into()));
        for input in ["", "12", "#12", "app#12", "octo/app#", "octo/app#0", "a/b/c#1"] {
            assert_eq!(
                parse(input),
                Err(format!(
                    "\"{input}\" is not a pull request. Enter its URL or owner/repo#number."
                )),
            );
        }
        assert!(parse("https://github.com/octo/app/issues/12").is_err());
        assert!(parse("https://github.com/octo/pull/12").is_err());
    }
}

/// Why a **Watch** stopped. A stopped Watch stays with its Thread, which
/// shows the reason, until the developer turns it on again or off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchStopReason {
    Merged,
    Closed,
    /// Reading the pull request failed this many times in a row.
    PollsFailed,
    /// The Thread got this many automatic messages in a row.
    WakeLimit,
    ThreadArchived,
    Unlinked,
}

impl WatchStopReason {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Merged => "merged",
            Self::Closed => "closed",
            Self::PollsFailed => "polls_failed",
            Self::WakeLimit => "wake_limit",
            Self::ThreadArchived => "thread_archived",
            Self::Unlinked => "unlinked",
        }
    }

    pub(crate) fn from_name(name: &str) -> Option<Self> {
        [
            Self::Merged,
            Self::Closed,
            Self::PollsFailed,
            Self::WakeLimit,
            Self::ThreadArchived,
            Self::Unlinked,
        ]
        .into_iter()
        .find(|reason| reason.name() == name)
    }

    /// For example "Stopped watching: the pull request was merged".
    pub fn description(self) -> &'static str {
        match self {
            Self::Merged => "Stopped watching: the pull request was merged",
            Self::Closed => "Stopped watching: the pull request was closed",
            Self::PollsFailed => "Stopped watching: GitHub couldn't be read 8 times in a row",
            Self::WakeLimit => "Stopped watching: the agent got 10 automatic messages in a row",
            Self::ThreadArchived => "Stopped watching: the Thread was archived",
            Self::Unlinked => "Stopped watching: the pull request was unlinked",
        }
    }
}

/// A pull request's **Watch**, as its Thread shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct WatchStatus {
    pub key: PullRequestKey,
    pub thread_id: ThreadId,
    /// `None` while it is watching.
    pub stop_reason: Option<WatchStopReason>,
    /// A message is waiting for the Thread to be idle or loaded.
    pub queued: bool,
    /// Newly failed checks wake the agent too.
    pub wakes_on_failed_checks: bool,
}

/// What turning on a Watch did.
#[derive(Clone, Debug, PartialEq)]
pub struct WatchStarted {
    /// The Thread that watched the pull request until now, with its title.
    pub moved_from: Option<(ThreadId, SharedString)>,
}

impl WatchStarted {
    /// The notice to show, such as "Watching moved from Fix the login form".
    pub fn notice(&self) -> Option<String> {
        self.moved_from
            .as_ref()
            .map(|(_, title)| format!("Watching moved from {title}"))
    }
}
