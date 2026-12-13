//! What the Host keeps about a Thread's pull requests: the Thread Branch and
//! Linked Pull Request in each of its repositories, and its Watches. They
//! live in the Thread's record, so every client shows the same ones.
//!
//! The Host reads each repository's checked-out branch whenever the Thread
//! sends a message, whoever sent it: a client, the queue or the Host itself.
//! Finding pull requests and polling GitHub stay in the Zed app (ADR 0011),
//! which writes what it finds here.

use crate::{
    AgentId, Host, HostState, ThreadKey,
    records::{Records, ThreadRecord, ThreadRecordNotification, session_entry},
    respond,
};
use agent_client_protocol::{
    Error, ErrorCode, JsonRpcRequest, JsonRpcResponse, UntypedMessage,
    v2::{Responder, schema as acp},
};
use anyhow::Result;
use scheduler::Task;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    path::{Component, Path, PathBuf},
    sync::Arc,
};
use util::ResultExt as _;

pub const THREAD_GITHUB_METHOD: &str = "_zed/thread_github";
pub const LINK_PULL_REQUEST_METHOD: &str = "_zed/link_pull_request";
pub const UNLINK_PULL_REQUEST_METHOD: &str = "_zed/unlink_pull_request";
pub const SET_WATCH_METHOD: &str = "_zed/set_watch";
pub const SET_WAKE_ON_FAILED_CHECKS_METHOD: &str = "_zed/set_wake_on_failed_checks";

/// The Watch stop reason the Host gives a Watch whose pull request a client
/// unlinked.
const UNLINKED_STOP_REASON: &str = "unlinked";

/// The Watch stop reason the Host gives the Watches of a Thread a client
/// archived.
const THREAD_ARCHIVED_STOP_REASON: &str = "thread_archived";

/// A Thread's Thread Branch and Linked Pull Request per repository, and its
/// Watches. Session list entries and `_zed/thread_record` carry it under
/// `_meta.zed.github`, which is left out while it's empty.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonRpcResponse)]
#[serde(rename_all = "camelCase")]
pub struct ThreadGitHub {
    /// The Thread's repositories, by their root folder, in the order the
    /// Host first saw them.
    #[serde(default)]
    pub folders: Vec<ThreadFolder>,
    #[serde(default)]
    pub watches: Vec<Watch>,
}

/// A Thread's Thread Branch and Linked Pull Request in one repository.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadFolder {
    /// The repository's root folder, on the Host's computer.
    pub path: String,
    /// `None` while no branch was checked out when the Host looked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<LinkedPullRequest>,
    /// Pull requests a client unlinked by hand, which discovery never links
    /// again.
    #[serde(default)]
    pub unlinked: Vec<PullRequestRef>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestRef {
    /// The GitHub host, such as `github.com`.
    pub host: String,
    pub owner: String,
    /// The repository's name.
    pub name: String,
    pub number: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkedPullRequest {
    pub pull_request: PullRequestRef,
    pub source: LinkSource,
}

/// How a Linked Pull Request got linked. A link set by hand always wins
/// over the others.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkSource {
    CreatedInZed,
    Discovered,
    SetByHand,
}

/// A Watch a Thread holds on one of its Linked Pull Requests. Exactly one
/// of the Host's Threads holds the Watch of a pull request. The polling
/// cursor stays in each Zed app.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Watch {
    pub pull_request: PullRequestRef,
    /// RFC 3339.
    pub started_at: String,
    #[serde(default)]
    pub wake_on_failed_checks: bool,
    /// Why a stopped Watch stopped, in the Zed app's words. `None` while it
    /// runs. A stopped Watch is kept so its Thread can show why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
}

impl Watch {
    pub(crate) fn is_active(&self) -> bool {
        self.stop_reason.is_none()
    }
}

/// `_zed/thread_github`: a Thread's [`ThreadGitHub`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_zed/thread_github", response = ThreadGitHub)]
#[serde(rename_all = "camelCase")]
pub struct ThreadGitHubRequest {
    pub session_id: acp::SessionId,
}

/// `_zed/link_pull_request`: links a pull request to one of the Thread's
/// repositories, or with no pull request drops the link. Only a change
/// `set_by_hand` replaces or drops a link set by hand, and discovery never
/// links a pull request unlinked by hand. Answers the Thread's fields after
/// the change, which every client of the agent gets as a
/// `_zed/thread_record`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_zed/link_pull_request", response = ThreadGitHub)]
#[serde(rename_all = "camelCase")]
pub struct LinkPullRequestRequest {
    pub session_id: acp::SessionId,
    /// A [`ThreadFolder::path`].
    pub folder: String,
    #[serde(default)]
    pub pull_request: Option<PullRequestRef>,
    pub source: LinkSource,
}

/// `_zed/unlink_pull_request`: unlinks a pull request from one of the
/// Thread's repositories by hand, so discovery never links it there again,
/// and stops the Thread's Watch of it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_zed/unlink_pull_request", response = ThreadGitHub)]
#[serde(rename_all = "camelCase")]
pub struct UnlinkPullRequestRequest {
    pub session_id: acp::SessionId,
    pub folder: String,
    pub pull_request: PullRequestRef,
}

/// `_zed/set_watch`: turns the Thread's Watch of one of its Linked Pull
/// Requests on, moving it from another Thread that held it, or off. Turning
/// it off with a `stopReason` keeps it as stopped, so the Thread shows why;
/// without one it's removed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_zed/set_watch", response = SetWatchResponse)]
#[serde(rename_all = "camelCase")]
pub struct SetWatchRequest {
    pub session_id: acp::SessionId,
    pub pull_request: PullRequestRef,
    pub watching: bool,
    #[serde(default)]
    pub stop_reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonRpcResponse)]
#[serde(rename_all = "camelCase")]
pub struct SetWatchResponse {
    pub github: ThreadGitHub,
    /// The Thread whose running Watch moved to this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved_from: Option<WatchMovedFrom>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WatchMovedFrom {
    pub agent: AgentId,
    pub session_id: acp::SessionId,
}

/// `_zed/set_wake_on_failed_checks`: turns the option of the Thread's
/// running Watch to also wake it on failed checks on or off.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_zed/set_wake_on_failed_checks", response = ThreadGitHub)]
#[serde(rename_all = "camelCase")]
pub struct SetWakeOnFailedChecksRequest {
    pub session_id: acp::SessionId,
    pub pull_request: PullRequestRef,
    pub wake: bool,
}

/// A Thread's [`ThreadGitHub`], and the branch read in flight.
#[derive(Default)]
pub(crate) struct PullRequests {
    pub(crate) github: ThreadGitHub,
    /// A newer read replaces, and so cancels, an older one.
    read: Option<Task<()>>,
}

/// A repository one of a Thread's folders is in.
struct Repository {
    root: String,
    branch: Option<String>,
}

impl ThreadGitHub {
    pub(crate) fn is_empty(&self) -> bool {
        self.folders.is_empty() && self.watches.is_empty()
    }

    /// Applies the Thread Branch rule to what the Host read when the Thread
    /// was created or sent a message: a repository's Thread Branch is the one
    /// checked out when the Host first saw the repository, replaced only when
    /// the Thread sends a message while another branch is checked out.
    /// Replacing it drops a link that wasn't set by hand, which belonged to
    /// the old branch.
    fn apply_repositories(&mut self, repositories: Vec<Repository>) -> bool {
        let mut changed = false;
        for repository in repositories {
            let Some(folder) = self
                .folders
                .iter_mut()
                .find(|folder| folder.path == repository.root)
            else {
                self.folders.push(ThreadFolder {
                    path: repository.root,
                    thread_branch: repository.branch,
                    link: None,
                    unlinked: Vec::new(),
                });
                changed = true;
                continue;
            };
            if let Some(branch) = repository.branch
                && folder.thread_branch.as_ref() != Some(&branch)
            {
                folder.thread_branch = Some(branch);
                if folder
                    .link
                    .as_ref()
                    .is_some_and(|link| link.source != LinkSource::SetByHand)
                {
                    folder.link = None;
                }
                changed = true;
            }
        }
        changed
    }

    /// Stops each running Watch, as archiving the Thread does, so that
    /// nothing wakes an archived Thread. Returns whether any ran.
    pub(crate) fn stop_watches_of_archived_thread(&mut self) -> bool {
        let mut stopped = false;
        for watch in self.watches.iter_mut().filter(|watch| watch.is_active()) {
            watch.stop_reason = Some(THREAD_ARCHIVED_STOP_REASON.to_string());
            stopped = true;
        }
        stopped
    }

    fn folder_mut(&mut self, path: &str) -> Result<&mut ThreadFolder, Error> {
        self.folders
            .iter_mut()
            .find(|folder| folder.path == path)
            .ok_or_else(|| {
                Error::invalid_params().data(format!("The Thread has no repository at {path}"))
            })
    }

    fn link(&mut self, request: LinkPullRequestRequest) -> Result<bool, Error> {
        let folder = self.folder_mut(&request.folder)?;
        let by_hand = request.source == LinkSource::SetByHand;
        if !by_hand {
            if folder
                .link
                .as_ref()
                .is_some_and(|link| link.source == LinkSource::SetByHand)
            {
                return Ok(false);
            }
            if request.source == LinkSource::Discovered
                && request
                    .pull_request
                    .as_ref()
                    .is_some_and(|pull_request| folder.unlinked.contains(pull_request))
            {
                return Ok(false);
            }
        }
        let link = request.pull_request.map(|pull_request| LinkedPullRequest {
            pull_request,
            source: request.source,
        });
        let mut changed = folder.link != link;
        if by_hand && let Some(link) = &link {
            let unlinked = folder.unlinked.len();
            folder
                .unlinked
                .retain(|pull_request| *pull_request != link.pull_request);
            changed |= folder.unlinked.len() != unlinked;
        }
        folder.link = link;
        Ok(changed)
    }

    fn unlink(&mut self, request: UnlinkPullRequestRequest) -> Result<bool, Error> {
        let folder = self.folder_mut(&request.folder)?;
        let mut changed = false;
        if folder
            .link
            .as_ref()
            .is_some_and(|link| link.pull_request == request.pull_request)
        {
            folder.link = None;
            changed = true;
        }
        if !folder.unlinked.contains(&request.pull_request) {
            folder.unlinked.push(request.pull_request.clone());
            changed = true;
        }
        if let Some(watch) = self.active_watch_mut(&request.pull_request) {
            watch.stop_reason = Some(UNLINKED_STOP_REASON.to_string());
            changed = true;
        }
        Ok(changed)
    }

    fn links(&self, pull_request: &PullRequestRef) -> bool {
        self.folders.iter().any(|folder| {
            folder
                .link
                .as_ref()
                .is_some_and(|link| link.pull_request == *pull_request)
        })
    }

    fn active_watch_mut(&mut self, pull_request: &PullRequestRef) -> Option<&mut Watch> {
        self.watches
            .iter_mut()
            .find(|watch| watch.pull_request == *pull_request && watch.is_active())
    }
}

impl HostState {
    pub(crate) fn thread_github_mut(
        &mut self,
        thread_key: &ThreadKey,
    ) -> Result<&mut ThreadGitHub, Error> {
        self.threads
            .get_mut(thread_key)
            .filter(|thread| thread.record.is_some())
            .map(|thread| &mut thread.pull_requests.github)
            .ok_or_else(|| {
                Error::new(
                    ErrorCode::RESOURCE_NOT_FOUND,
                    format!("There's no Thread with session {}", thread_key.session_id),
                )
            })
    }
}

impl Host {
    /// Reads the checked-out branch of each of the Thread's repositories,
    /// and applies the Thread Branch rule once it has them. Doesn't wait for
    /// `git`, so messages go out without delay.
    pub(crate) fn read_thread_branches(&self, state: &mut HostState, thread_key: &ThreadKey) {
        let Some(thread) = state.threads.get_mut(thread_key) else {
            return;
        };
        let Some(record) = &thread.record else {
            return;
        };
        let folders = record_folders(record);
        let weak_host = Arc::downgrade(&self.0);
        let thread_key = thread_key.clone();
        thread.pull_requests.read = Some(self.0.executor.spawn(async move {
            let mut repositories = Vec::<Repository>::new();
            for folder in folders {
                if let Some(repository) = read_repository(&folder).await
                    && !repositories
                        .iter()
                        .any(|known| known.root == repository.root)
                {
                    repositories.push(repository);
                }
            }
            if let Some(host) = Host::upgrade(&weak_host) {
                host.branches_read(&thread_key, repositories);
            }
        }));
    }

    /// Notes that the Thread sent the agent a message, so that its Thread
    /// Branches follow the branches checked out now.
    pub(crate) fn thread_sent_message(&self, thread_key: &ThreadKey) {
        let mut state = self.state();
        self.read_thread_branches(&mut state, thread_key);
    }

    fn branches_read(&self, thread_key: &ThreadKey, repositories: Vec<Repository>) {
        let mut state = self.state();
        let Ok(github) = state.thread_github_mut(thread_key) else {
            return;
        };
        if github.apply_repositories(repositories) {
            self.thread_github_changed(&state, thread_key);
        }
    }

    /// Saves a Thread's fields and sends its record to every client of its
    /// agent. Called under the state lock, so clients get changes in order.
    fn thread_github_changed(&self, state: &HostState, thread_key: &ThreadKey) {
        let Some(thread) = state.threads.get(thread_key) else {
            return;
        };
        self.0
            .records
            .save_thread_github(thread_key, &thread.pull_requests.github);
        let Some(session) = session_entry(thread_key, thread) else {
            return;
        };
        let notification = ThreadRecordNotification { session };
        for connection in state.clients_of(&thread_key.agent_id) {
            if let Err(error) = connection.send_notification(notification.clone()) {
                log::debug!("couldn't send a Thread's record: {error}");
            }
        }
    }

    /// Answers the Host's own requests about pull requests. Gives the
    /// responder back for any other method.
    pub(crate) fn handle_pull_request_request(
        &self,
        agent_id: &AgentId,
        request: &UntypedMessage,
        responder: Responder,
    ) -> Option<Responder> {
        let thread_key = |session_id: acp::SessionId| ThreadKey {
            agent_id: agent_id.clone(),
            session_id,
        };
        let result = match request.method() {
            THREAD_GITHUB_METHOD => parse::<ThreadGitHubRequest>(request).and_then(|read| {
                let mut state = self.state();
                to_value(&*state.thread_github_mut(&thread_key(read.session_id))?)
            }),
            LINK_PULL_REQUEST_METHOD => parse::<LinkPullRequestRequest>(request).and_then(|link| {
                self.change_thread_github(&thread_key(link.session_id.clone()), |github| {
                    github.link(link)
                })
                .and_then(|github| to_value(&github))
            }),
            UNLINK_PULL_REQUEST_METHOD => {
                parse::<UnlinkPullRequestRequest>(request).and_then(|unlink| {
                    self.change_thread_github(&thread_key(unlink.session_id.clone()), |github| {
                        github.unlink(unlink)
                    })
                    .and_then(|github| to_value(&github))
                })
            }
            SET_WATCH_METHOD => parse::<SetWatchRequest>(request).and_then(|set_watch| {
                self.set_watch(&thread_key(set_watch.session_id.clone()), set_watch)
                    .and_then(|response| to_value(&response))
            }),
            SET_WAKE_ON_FAILED_CHECKS_METHOD => parse::<SetWakeOnFailedChecksRequest>(request)
                .and_then(|set_wake| {
                    self.change_thread_github(&thread_key(set_wake.session_id.clone()), |github| {
                        let watch =
                            github
                                .active_watch_mut(&set_wake.pull_request)
                                .ok_or_else(|| {
                                    Error::invalid_params().data("The Thread doesn't watch it")
                                })?;
                        let changed = watch.wake_on_failed_checks != set_wake.wake;
                        watch.wake_on_failed_checks = set_wake.wake;
                        Ok(changed)
                    })
                    .and_then(|github| to_value(&github))
                }),
            _ => return Some(responder),
        };
        respond(responder, result);
        None
    }

    /// Changes a known Thread's fields, saving them and sending its record
    /// to every client if `change` reports a change.
    fn change_thread_github(
        &self,
        thread_key: &ThreadKey,
        change: impl FnOnce(&mut ThreadGitHub) -> Result<bool, Error>,
    ) -> Result<ThreadGitHub, Error> {
        let mut state = self.state();
        let github = state.thread_github_mut(thread_key)?;
        let changed = change(github)?;
        let github = github.clone();
        if changed {
            self.thread_github_changed(&state, thread_key);
        }
        Ok(github)
    }

    fn set_watch(
        &self,
        thread_key: &ThreadKey,
        request: SetWatchRequest,
    ) -> Result<SetWatchResponse, Error> {
        if !request.watching {
            let github = self.change_thread_github(thread_key, |github| {
                let watches = github.watches.len();
                match request.stop_reason {
                    Some(stop_reason) => {
                        if let Some(watch) = github.active_watch_mut(&request.pull_request) {
                            watch.stop_reason = Some(stop_reason);
                            return Ok(true);
                        }
                    }
                    None => github
                        .watches
                        .retain(|watch| watch.pull_request != request.pull_request),
                }
                Ok(github.watches.len() != watches)
            })?;
            return Ok(SetWatchResponse {
                github,
                moved_from: None,
            });
        }

        let started_at = self.now_utc().to_rfc3339();
        let mut state = self.state();
        let archived = state
            .threads
            .get(thread_key)
            .and_then(|thread| thread.record.as_ref())
            .is_some_and(|record| record.archived);
        let github = state.thread_github_mut(thread_key)?;
        if archived {
            return Err(Error::invalid_params().data("An archived Thread can't watch"));
        }
        if !github.links(&request.pull_request) {
            return Err(Error::invalid_params().data("The pull request isn't linked to the Thread"));
        }
        github
            .watches
            .retain(|watch| watch.pull_request != request.pull_request);
        github.watches.push(Watch {
            pull_request: request.pull_request.clone(),
            started_at,
            wake_on_failed_checks: false,
            stop_reason: None,
        });
        let github = github.clone();

        let mut moved_from = None;
        let mut others = Vec::new();
        for (other_key, other) in &mut state.threads {
            if other_key == thread_key {
                continue;
            }
            let watches = &mut other.pull_requests.github.watches;
            let Some(index) = watches
                .iter()
                .position(|watch| watch.pull_request == request.pull_request)
            else {
                continue;
            };
            if watches.remove(index).is_active() {
                moved_from = Some(WatchMovedFrom {
                    agent: other_key.agent_id.clone(),
                    session_id: other_key.session_id.clone(),
                });
            }
            others.push(other_key.clone());
        }
        for other_key in others {
            self.thread_github_changed(&state, &other_key);
        }
        self.thread_github_changed(&state, thread_key);
        Ok(SetWatchResponse { github, moved_from })
    }

    pub(crate) fn restore_thread_github(&self, saved: Vec<(ThreadKey, ThreadGitHub)>) {
        let mut state = self.state();
        for (thread_key, github) in saved {
            if let Ok(fields) = state.thread_github_mut(&thread_key) {
                *fields = github;
            }
        }
    }

    /// The branch reads in flight, for tests to wait for.
    #[cfg(test)]
    pub(crate) fn take_branch_reads(&self) -> Vec<Task<()>> {
        self.state()
            .threads
            .values_mut()
            .filter_map(|thread| thread.pull_requests.read.take())
            .collect()
    }
}

/// The Thread's `cwd` and `additionalDirectories`, in that order.
pub(crate) fn record_folders(record: &ThreadRecord) -> Vec<String> {
    let cwd = record.location.get("cwd").and_then(Value::as_str);
    let additional = record
        .location
        .get("additionalDirectories")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    cwd.into_iter()
        .chain(additional)
        .map(str::to_string)
        .collect()
}

/// The repository `folder` is in, and its checked-out branch. `None` for a
/// folder in no repository, or when `git` can't tell.
async fn read_repository(folder: &str) -> Option<Repository> {
    let path = Path::new(folder);
    // Saves running `git` for a folder that isn't on this computer.
    if !path.is_dir() {
        return None;
    }
    let up_to_root = git(path, &["rev-parse", "--show-cdup"]).await?;
    let branch = git(path, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .await
        .map(|branch| branch.trim().to_string())
        .filter(|branch| !branch.is_empty());
    Some(Repository {
        root: repository_root(folder, up_to_root.trim()),
        branch,
    })
}

/// `git`'s output, or `None` if it failed, as it does outside a repository
/// and, for `symbolic-ref`, with a detached HEAD.
pub(crate) async fn git(folder: &Path, args: &[&str]) -> Option<String> {
    let output = util::command::new_command("git")
        .arg("--no-optional-locks")
        .args(args)
        .current_dir(folder)
        .output()
        .await;
    match output {
        Ok(output) if output.status.success() => String::from_utf8(output.stdout).ok(),
        Ok(_) => None,
        Err(error) => {
            log::warn!("couldn't run git in {}: {error}", folder.display());
            None
        }
    }
}

/// The root of the repository `folder` is in, from `git rev-parse
/// --show-cdup`, written like `folder` so it matches the Thread's folders.
fn repository_root(folder: &str, up_to_root: &str) -> String {
    if up_to_root.is_empty() {
        return folder.to_string();
    }
    let mut root = PathBuf::new();
    for component in Path::new(folder).join(up_to_root).components() {
        match component {
            Component::ParentDir => {
                root.pop();
            }
            Component::CurDir => {}
            component => root.push(component.as_os_str()),
        }
    }
    root.to_string_lossy().into_owned()
}

fn parse<T: serde::de::DeserializeOwned>(request: &UntypedMessage) -> Result<T, Error> {
    serde_json::from_value(request.params().clone())
        .map_err(|error| Error::invalid_params().data(error.to_string()))
}

fn to_value(value: &impl Serialize) -> Result<Value, Error> {
    Ok(serde_json::to_value(value)?)
}

impl Records {
    pub(crate) fn save_thread_github(&self, thread_key: &ThreadKey, github: &ThreadGitHub) {
        if self.database.is_none() {
            return;
        }
        let Some(github) = serde_json::to_string(github).log_err() else {
            return;
        };
        let row = (
            thread_key.agent_id.as_str().to_string(),
            thread_key.session_id.to_string(),
            github,
        );
        self.write("a Thread's pull requests", move |connection| {
            connection.exec_bound(
                "INSERT INTO host_thread_github(agent_id, session_id, github)
                VALUES (?1, ?2, ?3)
                ON CONFLICT(agent_id, session_id) DO UPDATE SET github = excluded.github",
            )?(row)
        });
    }

    pub(crate) fn load_thread_github(&self) -> Result<Vec<(ThreadKey, ThreadGitHub)>> {
        let Some(database) = &self.database else {
            return Ok(Vec::new());
        };
        database.select::<(String, String, String)>(
            "SELECT agent_id, session_id, github FROM host_thread_github",
        )?()?
        .into_iter()
        .map(|(agent_id, session_id, github)| {
            Ok((
                ThreadKey {
                    agent_id: AgentId::from(agent_id.as_str()),
                    session_id: acp::SessionId::new(session_id),
                },
                serde_json::from_str(&github)?,
            ))
        })
        .collect()
    }
}
