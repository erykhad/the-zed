//! The checks on a pull request's head commit, the log tails of failed
//! GitHub Actions jobs, and the "Fix with agent" message.

use std::path::PathBuf;

use gpui::SharedString;
use serde::Deserialize;

use crate::hand_off::{repository_line, untrusted_github_text};
use crate::pull_request::{GitHubRepository, PullRequestKey};

/// How many lines of a failed job's log are kept, counted from its end.
pub const LOG_TAIL_LINES: usize = 200;
/// The most of a log's end that is kept, so a few very long lines can't make
/// a message huge.
const LOG_TAIL_MAX_BYTES: usize = 32 * 1024;
/// The most of a log that is downloaded into memory, from its end.
pub(crate) const LOG_DOWNLOAD_MAX_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CheckState {
    Failed,
    Pending,
    Neutral,
    Skipped,
    Passed,
}

/// A GitHub Actions job, whose log can be downloaded.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ActionsJob {
    /// The repository the workflow ran in.
    pub repository: GitHubRepository,
    pub id: u64,
}

/// What reading a failed job's log found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckLog {
    Tail(LogTail),
    /// GitHub has no log for the job, such as when it expired.
    Missing,
    /// Reading the log failed, for the reason given.
    Unreadable(SharedString),
}

/// The end of a log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogTail {
    pub text: String,
    /// Whether lines before `text` were left out.
    pub truncated: bool,
}

/// A check run or commit status on the head commit, as github.com lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    /// The name github.com shows, such as `CI / test (pull_request)`.
    pub name: SharedString,
    pub state: CheckState,
    /// Where it can be read on GitHub or the service that ran it.
    pub url: Option<SharedString>,
    /// Set when it is a GitHub Actions job.
    pub actions_job: Option<ActionsJob>,
    /// The log's end, read only for failed GitHub Actions jobs.
    pub log: Option<CheckLog>,
}

/// The checks of a pull request's head commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullRequestChecks {
    pub head_ref_name: SharedString,
    pub head_sha: SharedString,
    /// Failed first, then pending, neutral, skipped and passed, each by name.
    pub checks: Vec<Check>,
}

impl PullRequestChecks {
    pub fn failed(&self) -> impl Iterator<Item = &Check> {
        self.checks
            .iter()
            .filter(|check| check.state == CheckState::Failed)
    }
}

/// The end of a log: its last [`LOG_TAIL_LINES`] lines, and no more than
/// [`LOG_TAIL_MAX_BYTES`]. `cut_at_start` says the log's start was already
/// left out when it was downloaded.
pub fn log_tail(log: &[u8], cut_at_start: bool) -> LogTail {
    let log = String::from_utf8_lossy(log);
    let log = log.trim_end_matches(['\r', '\n']);
    let lines = log.lines().collect::<Vec<_>>();
    let mut start = lines.len().saturating_sub(LOG_TAIL_LINES);
    let mut size = lines[start..]
        .iter()
        .map(|line| line.len() + 1)
        .sum::<usize>();
    while size > LOG_TAIL_MAX_BYTES && start + 1 < lines.len() {
        size -= lines[start].len() + 1;
        start += 1;
    }
    let mut text = lines[start..].join("\n");
    let mut truncated = cut_at_start || start > 0;
    if text.len() > LOG_TAIL_MAX_BYTES {
        let mut cut = text.len() - LOG_TAIL_MAX_BYTES;
        while !text.is_char_boundary(cut) {
            cut += 1;
        }
        text.drain(..cut);
        truncated = true;
    }
    LogTail { text, truncated }
}

/// What the "Fix with agent" message needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FixChecks {
    pub repository_name: SharedString,
    pub folder: PathBuf,
    pub key: PullRequestKey,
    pub branch: SharedString,
    /// The failed checks, with the log tails of GitHub Actions jobs.
    pub failed: Vec<Check>,
}

/// Asks the agent to fix the failed checks this branch caused, and to ask
/// about the others. Log text is framed as untrusted data.
pub fn fix_checks_message(request: &FixChecks) -> String {
    let key = &request.key;
    let mut message = repository_line(&request.repository_name, &request.folder);
    message.push_str(&format!(
        "\n\nThese checks failed on the pull request {}/{}#{} for the branch `{}`:\n",
        key.repository.owner, key.repository.name, key.number, request.branch
    ));
    for check in &request.failed {
        message.push_str(&format!("\n- `{}`", single_line(&check.name)));
        if let Some(url) = &check.url {
            message.push_str(&format!(": {url}"));
        }
        let note = match (&check.actions_job, &check.log) {
            (None, _) => Some("not a GitHub Actions job, so its log isn't included"),
            (Some(_), Some(CheckLog::Missing)) => Some("GitHub has no log for it"),
            (Some(_), Some(CheckLog::Unreadable(_))) => Some("its log couldn't be read"),
            (Some(_), None) => Some("its log wasn't read"),
            (Some(_), Some(CheckLog::Tail(_))) => None,
        };
        if let Some(note) = note {
            message.push_str(&format!(" ({note})"));
        }
    }
    message.push_str(
        "\n\nFix only the failures this branch caused. If a failure looks unrelated to this \
         branch, such as a flaky test, an outage, or a failure that is also on the base \
         branch, don't fix it: tell me what you found and ask me what to do.",
    );
    for check in &request.failed {
        let Some(CheckLog::Tail(tail)) = &check.log else {
            continue;
        };
        let name = single_line(&check.name);
        let what = if tail.truncated {
            format!("The end of the log of `{name}`")
        } else {
            format!("The log of `{name}`")
        };
        message.push_str("\n\n");
        message.push_str(&untrusted_github_text(&what, &tail.text));
    }
    message
}

/// The automatic message the Watch sends for checks that newly failed on
/// the head commit `head_sha`: the "Fix with agent" message, after a line
/// saying the Watch sent it.
pub fn watch_checks_message(request: &FixChecks, head_sha: &str) -> String {
    let key = &request.key;
    format!(
        "Sent automatically by the Watch for {}/{}#{}: checks failed on the commit `{}`.\n\n{}",
        key.repository.owner,
        key.repository.name,
        key.number,
        single_line(head_sha),
        fix_checks_message(request)
    )
}

fn single_line(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('`', "'")
}

pub(crate) const PULL_REQUEST_CHECKS_QUERY: &str = "
query PullRequestChecks($owner: String!, $name: String!, $number: Int!, $after: String) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      headRefName
      headRefOid
      commits(last: 1) {
        nodes {
          commit {
            statusCheckRollup {
              contexts(first: 100, after: $after) {
                pageInfo { hasNextPage endCursor }
                nodes {
                  __typename
                  ... on CheckRun {
                    name
                    status
                    conclusion
                    detailsUrl
                    databaseId
                    checkSuite {
                      app { slug }
                      repository { name owner { login } }
                      workflowRun { event workflow { name } }
                    }
                  }
                  ... on StatusContext { context state targetUrl }
                }
              }
            }
          }
        }
      }
    }
  }
}
";

#[derive(Deserialize)]
pub(crate) struct ChecksData {
    repository: Option<ChecksRepositoryNode>,
}

impl ChecksData {
    pub(crate) fn into_page(self) -> Option<ChecksPage> {
        self.repository?.pull_request
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChecksRepositoryNode {
    pull_request: Option<ChecksPage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ChecksPage {
    pub head_ref_name: String,
    pub head_ref_oid: String,
    commits: ChecksCommits,
}

impl ChecksPage {
    /// The contexts on this page, and the cursor of the next page.
    pub(crate) fn into_contexts(self) -> (Vec<CheckContextNode>, Option<String>) {
        let Some(contexts) = self
            .commits
            .nodes
            .into_iter()
            .flatten()
            .next()
            .and_then(|node| node.commit.status_check_rollup)
            .map(|rollup| rollup.contexts)
        else {
            return (Vec::new(), None);
        };
        let next_page = contexts
            .page_info
            .has_next_page
            .then_some(contexts.page_info.end_cursor)
            .flatten();
        (contexts.nodes.into_iter().flatten().collect(), next_page)
    }
}

#[derive(Deserialize)]
struct ChecksCommits {
    nodes: Vec<Option<ChecksCommitNode>>,
}

#[derive(Deserialize)]
struct ChecksCommitNode {
    commit: ChecksCommit,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChecksCommit {
    status_check_rollup: Option<ChecksRollup>,
}

#[derive(Deserialize)]
struct ChecksRollup {
    contexts: ChecksConnection,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChecksConnection {
    page_info: ChecksPageInfo,
    nodes: Vec<Option<CheckContextNode>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChecksPageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "__typename")]
pub(crate) enum CheckContextNode {
    CheckRun(CheckRunNode),
    StatusContext(StatusContextNode),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CheckRunNode {
    name: String,
    status: String,
    conclusion: Option<String>,
    details_url: Option<String>,
    database_id: Option<u64>,
    check_suite: Option<CheckSuiteNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CheckSuiteNode {
    app: Option<AppNode>,
    repository: Option<CheckRepositoryNode>,
    workflow_run: Option<WorkflowRunNode>,
}

#[derive(Deserialize)]
struct AppNode {
    slug: String,
}

#[derive(Deserialize)]
struct CheckRepositoryNode {
    name: String,
    owner: CheckOwnerNode,
}

#[derive(Deserialize)]
struct CheckOwnerNode {
    login: String,
}

#[derive(Deserialize)]
struct WorkflowRunNode {
    event: Option<String>,
    workflow: Option<WorkflowNode>,
}

#[derive(Deserialize)]
struct WorkflowNode {
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StatusContextNode {
    context: String,
    state: String,
    target_url: Option<String>,
}

impl CheckContextNode {
    /// The check, without its log. `host` is the pull request's host.
    pub(crate) fn into_check(self, host: &SharedString) -> Check {
        match self {
            Self::CheckRun(run) => {
                let state = if run.status != "COMPLETED" {
                    CheckState::Pending
                } else {
                    match run.conclusion.as_deref() {
                        Some("SUCCESS") => CheckState::Passed,
                        Some("NEUTRAL") | Some("STALE") => CheckState::Neutral,
                        Some("SKIPPED") => CheckState::Skipped,
                        _ => CheckState::Failed,
                    }
                };
                let suite = run.check_suite;
                let is_actions = suite
                    .as_ref()
                    .and_then(|suite| suite.app.as_ref())
                    .is_some_and(|app| app.slug == "github-actions");
                let actions_job = is_actions
                    .then(|| {
                        let repository = suite.as_ref()?.repository.as_ref()?;
                        Some(ActionsJob {
                            repository: GitHubRepository::new(
                                host.clone(),
                                repository.owner.login.clone(),
                                repository.name.clone(),
                            ),
                            id: run.database_id?,
                        })
                    })
                    .flatten();
                let workflow_run = suite.and_then(|suite| suite.workflow_run);
                let name = match workflow_run {
                    Some(WorkflowRunNode {
                        event,
                        workflow: Some(workflow),
                    }) => {
                        let mut name = format!("{} / {}", workflow.name, run.name);
                        if let Some(event) = event {
                            name.push_str(&format!(" ({event})"));
                        }
                        name
                    }
                    _ => run.name,
                };
                Check {
                    name: name.into(),
                    state,
                    url: run.details_url.map(Into::into),
                    actions_job,
                    log: None,
                }
            }
            Self::StatusContext(status) => Check {
                name: status.context.into(),
                state: match status.state.as_str() {
                    "SUCCESS" => CheckState::Passed,
                    "PENDING" | "EXPECTED" => CheckState::Pending,
                    _ => CheckState::Failed,
                },
                url: status.target_url.map(Into::into),
                actions_job: None,
                log: None,
            },
        }
    }
}

/// Sorts checks as github.com lists them: failed first, then pending,
/// neutral, skipped and passed, each by name.
pub(crate) fn sort_checks(checks: &mut [Check]) {
    checks.sort_by(|a, b| {
        a.state
            .cmp(&b.state)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
}
