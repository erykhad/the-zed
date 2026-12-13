mod archive_offer;
mod host_threads;
mod merge_actions;
mod watch;

pub use archive_offer::{ArchiveOffer, ArchiveWarning};
pub use watch::WatchThreadLoader;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::checks::{FixChecks, PullRequestChecks, fix_checks_message};
use crate::client::{Client, ReadTicket, SearchTicket};
use crate::hand_off::{
    HandOff, HandOffSubject, HandOffThread, WriteDescription, sort_hand_off_threads,
    write_description_message,
};
use crate::merge::UnpushedCommits;
use crate::persistence::{
    GitHubDb, Link, StoredFolder, ThreadFolder, UnlinkedPullRequest, WatchRecord,
};
use crate::pull_request::{
    BranchPullRequest, CreatePullRequestError, GitHubRepository, LinkFolder, LinkSource,
    LinkedPullRequest, LinkedThread, NewPullRequest, PullRequest, PullRequestChoice,
    PullRequestDefaults, PullRequestDiscussion, PullRequestKey, PullRequestTarget,
};
use crate::send_to_agent::{DiscussionItem, discussion_message};
use crate::{GitHubDependencies, GitHubSettings};
use acp_thread::{AcpThread, AcpThreadEvent};
use agent_servers::HostConnectionState;
use agent_ui::ThreadId;
use agent_ui::thread_metadata_store::{ThreadMetadata, ThreadMetadataStore};
use anyhow::{Context as _, Result, anyhow};
use askpass::AskPassDelegate;
use chrono::Utc;
use collections::{HashMap, HashSet};
use futures::StreamExt as _;
use futures::channel::mpsc;
use git::repository::{PushOptions, UpstreamTracking};
use git::{GitHostingProvider as _, GitHostingProviderRegistry};
use git_hosting_providers::Github;
use gpui::{
    App, AppContext as _, AsyncApp, Context, Entity, EntityId, Global, SharedString, Subscription,
    Task, TaskExt as _, WeakEntity, WindowId,
};
use project::git_store::{
    GitStore, GitStoreEvent, Repository, RepositoryEvent, RepositorySnapshot,
};
use project::{Project, ProjectPath};
use settings::{Settings as _, SettingsStore};
use util::rel_path::RelPath;

const FOCUS_REFRESH_INTERVAL: Duration = Duration::from_secs(60);
const OPEN_PULL_REQUEST_REFRESH_INTERVAL: Duration = Duration::from_secs(2 * 60);
/// For a branch on GitHub with no open pull request, on a Thread active in
/// the last `RECENT_THREAD_ACTIVITY`.
const RECENT_BRANCH_REFRESH_INTERVAL: Duration = Duration::from_secs(10 * 60);
const RECENT_THREAD_ACTIVITY: chrono::TimeDelta = chrono::TimeDelta::hours(24);
/// For an open pull request whose Threads weren't active in the last
/// `ACTIVE_THREAD_ACTIVITY`, unless it is checked out, watched or open in a tab.
const IDLE_PULL_REQUEST_REFRESH_INTERVAL: Duration = Duration::from_secs(20 * 60);
const ACTIVE_THREAD_ACTIVITY: chrono::TimeDelta = chrono::TimeDelta::hours(48);
/// Timers due within this of one that fires run with it, so their reads go
/// out in one request.
const DUE_TOGETHER: Duration = Duration::from_secs(10);
/// Lookups after a detected push, counted from the push, until an open pull
/// request appears.
const PUSH_FOLLOW_UPS: [Duration; 3] = [
    Duration::from_secs(10),
    Duration::from_secs(30),
    Duration::from_secs(2 * 60),
];

struct GlobalPullRequestStore(Entity<PullRequestStore>);

impl Global for GlobalPullRequestStore {}

/// Finds the GitHub pull request of every repository's checked-out branch in
/// every open project, and each Thread's Linked Pull Requests, and keeps them
/// fresh.
///
/// A branch's pull request lives in the repository of its push remote, or in
/// that repository's fork parent, and must come from the push remote's owner.
/// An open pull request always matches. A merged or closed one matches only
/// while the branch tip is part of it, so a reused branch name never shows an
/// old pull request. Nothing is looked up on the default branch or with no
/// branch checked out.
///
/// Each Thread created while the store runs gets a Thread Branch per
/// repository folder: the branch checked out there when the Thread was
/// created, replaced only when the Thread sends a message while another
/// branch is checked out. Its Linked Pull Request is stored by number. An
/// open one, or one set by hand, is kept. A merged or closed one is kept only
/// while the Thread Branch's tip is part of it; otherwise the link is dropped
/// and the Thread Branch is searched again, as for the checked-out branch. A
/// search that finds an open pull request stores it as the link.
pub struct PullRequestStore {
    client: Arc<Client>,
    enabled: bool,
    db_writes: mpsc::UnboundedSender<DatabaseWrite>,
    git_stores: HashMap<EntityId, TrackedGitStore>,
    repositories: HashMap<EntityId, TrackedRepository>,
    branch_lookups: HashMap<LookupKey, BranchLookup>,
    /// Linked Pull Requests of folders whose repository isn't open in any
    /// project, so only the link itself can be read, and pull requests open
    /// in a view.
    link_lookups: HashMap<PullRequestKey, LinkLookup>,
    /// The views showing each pull request, by entity, until they are released.
    viewers: HashMap<PullRequestKey, HashMap<EntityId, Subscription>>,
    database_rows: DatabaseRows,
    threads: HashMap<ThreadId, TrackedThread>,
    /// Every Thread ID seen since the metadata store loaded. Any other ID is a
    /// new Thread.
    seen_thread_ids: HashSet<ThreadId>,
    last_focus_refresh: Option<Instant>,
    /// Windows that are active, once any window reported its activation.
    /// Until then Zed counts as focused.
    active_windows: Option<HashSet<WindowId>>,
    paired_device_connected: bool,
    /// Per Thread, the finished pull requests of the archive offer the
    /// developer declined.
    declined_archive_offers: HashMap<ThreadId, Vec<PullRequestKey>>,
    /// The Thread last chosen for each hand-off subject, by subject key.
    hand_off_threads: HashMap<String, ThreadId>,
    /// One Watch per pull request, watching or stopped.
    watches: HashMap<PullRequestKey, watch::Watch>,
    /// Automatic Watch messages in a row, per Thread.
    watch_wakes: HashMap<ThreadId, u32>,
    /// Root Threads loaded anywhere, for Watch messages.
    acp_threads: Vec<WeakEntity<AcpThread>>,
    /// Threads that run in a Host, whose folders and Watches come from the
    /// Host's record.
    host_threads: HashMap<ThreadId, host_threads::HostThreadLink>,
    host_connections: Vec<WeakEntity<HostConnectionState>>,
    _db_writer: Task<()>,
    _subscriptions: Vec<Subscription>,
}

enum DatabaseRows {
    Loading,
    Loaded(HashMap<ThreadId, Vec<ThreadFolder>>),
    Merged,
}

#[derive(Debug)]
enum DatabaseWrite {
    SaveFolder(ThreadId, ThreadFolder),
    DeleteFolder(ThreadId, PathBuf),
    DeleteThread(ThreadId),
    SaveHandOffThread(HandOffSubject, ThreadId),
    SaveUnlinked(ThreadId, PathBuf, Vec<PullRequestKey>),
    SaveWatch(WatchRecord),
    DeleteWatch(PullRequestKey),
    SaveWatchWakes(ThreadId, u32),
}

struct TrackedGitStore {
    project: WeakEntity<Project>,
    _subscriptions: Vec<Subscription>,
}

struct TrackedRepository {
    repository: WeakEntity<Repository>,
    git_store_id: EntityId,
    work_directory: Arc<Path>,
    checked_out: Option<SharedString>,
    remote_urls: Option<RemoteUrls>,
}

struct TrackedThread {
    metadata: ThreadMetadata,
    /// One per repository root, so the folders of one repository share
    /// their Thread Branch and Linked Pull Request.
    folders: Vec<ThreadFolder>,
}

impl TrackedThread {
    /// The entry of the repository root that contains `folder`.
    fn folder(&self, folder: &Path) -> Option<&ThreadFolder> {
        self.folders
            .iter()
            .filter(|entry| folder.starts_with(&entry.path))
            .max_by_key(|entry| entry.path.components().count())
    }

    fn folder_mut(&mut self, folder: &Path) -> Option<&mut ThreadFolder> {
        self.folders
            .iter_mut()
            .filter(|entry| folder.starts_with(&entry.path))
            .max_by_key(|entry| entry.path.components().count())
    }
}

/// A branch of a repository, looked up for the git panel when it is checked
/// out, and for the Threads whose Thread Branch it is.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct LookupKey {
    repository_id: EntityId,
    branch: SharedString,
}

struct BranchLookup {
    branch: LocalBranch,
    target: Option<LookupTarget>,
    /// The pull request a search by the branch name finds.
    status: BranchPullRequest,
    /// The Linked Pull Requests of Threads on this branch that are still linked.
    links: HashMap<PullRequestKey, PullRequest>,
    /// The links read by the last refresh, found or not.
    checked_links: HashSet<PullRequestKey>,
    refresh: Option<Task<()>>,
    /// Whether the running refresh was started by a push.
    refresh_is_push: bool,
    timer: Option<Task<()>>,
    timer_interval: Option<Duration>,
    /// When the timer fires, until it fired.
    timer_deadline: Option<Instant>,
    /// The timer fired while timers were paused.
    timer_due: bool,
    /// The last state seen with nothing left to push, or `None` when the
    /// branch hasn't been in such a state yet. Unknown (`None`) until the
    /// branch tip is known.
    pushed: Option<Option<PushedState>>,
    follow_ups: Option<Task<()>>,
}

/// A branch's upstream ref and tip, when it has nothing left to push.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PushedState {
    upstream_ref: SharedString,
    tip: SharedString,
}

#[derive(Default)]
struct LinkLookup {
    pull_request: Option<PullRequest>,
    /// Read only while a view shows the pull request.
    discussion: Option<PullRequestDiscussion>,
    /// Read only while a view shows the pull request.
    checks: Option<PullRequestChecks>,
    refresh: Option<Task<()>>,
    timer: Option<Task<()>>,
    timer_interval: Option<Duration>,
    /// When the timer fires, until it fired.
    timer_deadline: Option<Instant>,
    timer_due: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum FolderLookup {
    Branch(LookupKey),
    Link(PullRequestKey),
    None,
}

/// What reading a Linked Pull Request by number found.
enum LinkCheck {
    Found {
        pull_request: PullRequest,
        /// Whether the Thread Branch's tip is part of a merged or closed pull
        /// request. `None` when it wasn't checked or couldn't be.
        tip_contained: Option<bool>,
    },
    /// GitHub has no such pull request, or it isn't visible with this token.
    Missing,
}

/// The parts of a repository's state that decide which pull request a branch has.
#[derive(Clone, Debug, PartialEq)]
struct LocalBranch {
    name: SharedString,
    upstream_ref: Option<SharedString>,
    /// Commits not on the upstream, when the upstream is tracked.
    ahead: Option<u32>,
    tip: Option<SharedString>,
    remote_default_branch: Option<SharedString>,
    origin_url: Option<String>,
    upstream_url: Option<String>,
}

impl LocalBranch {
    /// `None` while the tip is unknown, else the pushed state, if the
    /// branch has an upstream and nothing left to push.
    fn pushed_state(&self) -> Option<Option<PushedState>> {
        let tip = self.tip.clone()?;
        Some(match (&self.upstream_ref, self.ahead) {
            (Some(upstream_ref), Some(0)) => Some(PushedState {
                upstream_ref: upstream_ref.clone(),
                tip,
            }),
            _ => None,
        })
    }

    /// Commits on the branch that its pull request, with head `head_sha`,
    /// may not have: commits not pushed to the upstream, or any commits when
    /// there is no upstream. `None` when the tip is the head or unknown, and
    /// when the upstream is gone, so there is nothing to count against.
    fn unpushed_commits(&self, head_sha: Option<&SharedString>) -> Option<UnpushedCommits> {
        let tip = self.tip.as_ref()?;
        if Some(tip) == head_sha {
            return None;
        }
        let count = match self.ahead {
            Some(0) => return None,
            Some(ahead) => Some(ahead),
            None if self.upstream_ref.is_some() => return None,
            None => None,
        };
        Some(UnpushedCommits {
            branch: self.name.clone(),
            count,
        })
    }
}

/// Remote URLs by remote name, read once and reused until the synced
/// `origin` and `upstream` URLs change or the window is focused.
#[derive(Clone)]
struct RemoteUrls {
    read_with: (Option<String>, Option<String>),
    by_name: HashMap<String, String>,
}

#[derive(Clone, Debug, PartialEq)]
struct LookupTarget {
    repository: GitHubRepository,
    head: SharedString,
    tip: Option<SharedString>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RefreshReason {
    /// The branch, its upstream, its tip or the remotes changed.
    BranchChanged,
    /// Focus, the periodic timer or a new link. Skipped while a lookup runs.
    Requested,
    /// A push from Zed, or one detected in the branch state. Replaces a
    /// running lookup, which may predate the push.
    Pushed,
    /// A token was saved or deleted. Replaces a running lookup, which may use the old token.
    TokenChanged,
    /// Zed changed the pull request, such as resolving a Review Conversation.
    /// Replaces a running lookup, which may predate the change.
    Edited,
}

/// A change to a Review Conversation made from Zed.
enum ReviewConversationEdit {
    Reply(String),
    SetResolved(bool),
}

enum Resolution {
    NotApplicable,
    Target(LookupTarget),
}

struct RefreshInput {
    client: Arc<Client>,
    enabled: bool,
    repository: Entity<Repository>,
    branch: LocalBranch,
    remote_urls: Option<RemoteUrls>,
    previous_target: Option<LookupTarget>,
    status: BranchPullRequest,
    shows_finished_pull_request: bool,
    /// Whether every link of a Thread folder on the branch was read before.
    all_links_read: bool,
    /// Every linked pull request, with whether all folders linking it set it by hand.
    links: HashMap<PullRequestKey, bool>,
}

impl PullRequestStore {
    pub fn global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalPullRequestStore>()
            .map(|global| global.0.clone())
    }

    /// Creates the store, makes it global, and starts tracking the
    /// repositories of every project created from now on, and the Threads
    /// created from now on.
    pub fn init_global(dependencies: GitHubDependencies, cx: &mut App) -> Entity<Self> {
        let store = cx.new(|cx| Self::new(dependencies, cx));
        cx.set_global(GlobalPullRequestStore(store.clone()));
        cx.observe_new::<Project>({
            let store = store.downgrade();
            move |project, _, cx| {
                let git_store = project.git_store().clone();
                let project = cx.entity().downgrade();
                store
                    .update(cx, |store, cx| {
                        store.track_git_store(project, git_store, cx)
                    })
                    .ok();
            }
        })
        .detach();
        cx.observe_new::<AcpThread>({
            let store = store.downgrade();
            move |thread, _, cx| {
                if thread.parent_session_id().is_some() {
                    return;
                }
                let thread = cx.entity();
                let store = store.clone();
                cx.defer(move |cx| {
                    store
                        .update(cx, |this, cx| {
                            this.acp_threads.push(thread.downgrade());
                            cx.subscribe(&thread, |this, thread, event, cx| match event {
                                AcpThreadEvent::Stopped { .. } => {
                                    this.turn_ended(&thread, cx);
                                    this.deliver_watch_messages(cx);
                                }
                                AcpThreadEvent::StatusChanged
                                | AcpThreadEvent::ToolAuthorizationReceived(_) => {
                                    this.deliver_watch_messages(cx);
                                }
                                _ => {}
                            })
                            .detach();
                            this.deliver_watch_messages(cx);
                        })
                        .ok();
                });
            }
        })
        .detach();
        cx.observe_new::<HostConnectionState>({
            let store = store.downgrade();
            move |_, _, cx| {
                let state = cx.entity();
                let store = store.clone();
                cx.defer(move |cx| {
                    store
                        .update(cx, |store, cx| store.track_host_connection(state, cx))
                        .log_err();
                });
            }
        })
        .detach();
        cx.on_window_closed({
            let store = store.downgrade();
            move |cx, window_id| {
                store
                    .update(cx, |store, cx| {
                        store.window_activation_changed(window_id, false, cx)
                    })
                    .ok();
            }
        })
        .detach();
        store
    }

    fn new(dependencies: GitHubDependencies, cx: &mut Context<Self>) -> Self {
        let enabled = GitHubSettings::get_global(cx).github_integration;
        let db = GitHubDb::global(cx);

        let (db_writes, mut writes) = mpsc::unbounded::<DatabaseWrite>();
        let db_writer = cx.background_spawn({
            let db = db.clone();
            async move {
                while let Some(write) = writes.next().await {
                    let result = match write {
                        DatabaseWrite::SaveFolder(thread_id, folder) => {
                            db.save_thread_folder(thread_id, folder).await
                        }
                        DatabaseWrite::DeleteFolder(thread_id, path) => {
                            db.delete_thread_folder(thread_id, path).await
                        }
                        DatabaseWrite::DeleteThread(thread_id) => db.delete_thread(thread_id).await,
                        DatabaseWrite::SaveHandOffThread(subject, thread_id) => {
                            db.save_hand_off_thread(&subject, thread_id).await
                        }
                        DatabaseWrite::SaveUnlinked(thread_id, path, unlinked) => {
                            db.save_unlinked_pull_requests(thread_id, path, unlinked)
                                .await
                        }
                        DatabaseWrite::SaveWatch(record) => db.save_watch(record).await,
                        DatabaseWrite::DeleteWatch(key) => db.delete_watch(key).await,
                        DatabaseWrite::SaveWatchWakes(thread_id, count) => {
                            db.save_watch_wakes(thread_id, count).await
                        }
                    };
                    result.log_err();
                }
            }
        });

        let load = cx.background_spawn(async move {
            (
                db.list_thread_folders().log_err().unwrap_or_default(),
                db.list_unlinked_pull_requests()
                    .log_err()
                    .unwrap_or_default(),
                db.list_hand_off_threads().log_err().unwrap_or_default(),
                db.list_watches().log_err().unwrap_or_default(),
                db.list_watch_wakes().log_err().unwrap_or_default(),
            )
        });
        cx.spawn(async move |this, cx| {
            let (rows, unlinked_rows, hand_off_threads, watches, watch_wakes) = load.await;
            this.update(cx, |this, cx| {
                for record in watches {
                    this.watches
                        .insert(record.key.clone(), watch::Watch::restored(record));
                }
                for (thread_id, count) in watch_wakes {
                    this.watch_wakes
                        .insert(thread_id, u32::try_from(count).unwrap_or(u32::MAX));
                }
                for (subject, thread_id) in hand_off_threads {
                    this.hand_off_threads.entry(subject).or_insert(thread_id);
                }
                let mut threads = HashMap::<ThreadId, Vec<ThreadFolder>>::default();
                for StoredFolder { thread_id, folder } in rows {
                    threads.entry(thread_id).or_default().push(folder);
                }
                for UnlinkedPullRequest {
                    thread_id,
                    folder,
                    key,
                } in unlinked_rows
                {
                    if let Some(thread_folder) = threads
                        .get_mut(&thread_id)
                        .and_then(|folders| folders.iter_mut().find(|row| row.path == folder))
                    {
                        thread_folder.unlinked.push(key);
                    }
                }
                this.database_rows = DatabaseRows::Loaded(threads);
                this.sync_threads(cx);
            })
        })
        .detach_and_log_err(cx);

        let mut subscriptions = vec![cx.observe_global::<SettingsStore>(Self::settings_changed)];
        if let Some(thread_metadata) = ThreadMetadataStore::try_global(cx) {
            subscriptions.push(cx.observe(&thread_metadata, |this, _, cx| this.sync_threads(cx)));
        }

        Self {
            client: Arc::new(Client::new(dependencies, cx.background_executor().clone())),
            enabled,
            db_writes,
            git_stores: HashMap::default(),
            repositories: HashMap::default(),
            branch_lookups: HashMap::default(),
            link_lookups: HashMap::default(),
            viewers: HashMap::default(),
            database_rows: DatabaseRows::Loading,
            threads: HashMap::default(),
            seen_thread_ids: HashSet::default(),
            last_focus_refresh: None,
            active_windows: None,
            paired_device_connected: false,
            declined_archive_offers: HashMap::default(),
            hand_off_threads: HashMap::default(),
            watches: HashMap::default(),
            watch_wakes: HashMap::default(),
            acp_threads: Vec::new(),
            host_threads: HashMap::default(),
            host_connections: Vec::new(),
            _db_writer: db_writer,
            _subscriptions: subscriptions,
        }
    }

    /// The pull request of the repository's checked-out branch.
    pub fn branch_pull_request(&self, repository: &Entity<Repository>) -> BranchPullRequest {
        self.repositories
            .get(&repository.entity_id())
            .and_then(|tracked| {
                self.branch_lookups.get(&LookupKey {
                    repository_id: repository.entity_id(),
                    branch: tracked.checked_out.clone()?,
                })
            })
            .map(|lookup| lookup.status.clone())
            .unwrap_or_default()
    }

    /// The Thread's Linked Pull Requests, one per repository folder that has
    /// one, in the Thread's folder order. Empty for archived Threads and for
    /// Threads created before the store ran.
    pub fn linked_pull_requests(&self, thread_id: ThreadId, cx: &App) -> Vec<LinkedPullRequest> {
        let Some(thread) = self.threads.get(&thread_id) else {
            return Vec::new();
        };
        if !self.enabled || thread.metadata.archived {
            return Vec::new();
        }
        thread
            .folders
            .iter()
            .filter_map(|folder| {
                let (pull_request, link_source) =
                    match self.folder_lookup(&thread.metadata, folder, cx) {
                        FolderLookup::Branch(key) => {
                            let lookup = self.branch_lookups.get(&key)?;
                            match &folder.link {
                                Some(link) => {
                                    (lookup.links.get(&link.key)?.clone(), Some(link.source))
                                }
                                None => (
                                    lookup
                                        .status
                                        .pull_request()
                                        .filter(|pull_request| {
                                            !folder.unlinked.contains(&pull_request.key)
                                        })?
                                        .clone(),
                                    None,
                                ),
                            }
                        }
                        FolderLookup::Link(key) => {
                            let lookup = self.link_lookups.get(&key)?;
                            (
                                lookup.pull_request.clone()?,
                                folder.link.as_ref().map(|link| link.source),
                            )
                        }
                        FolderLookup::None => return None,
                    };
                let is_finished = thread
                    .metadata
                    .created_at
                    .is_some_and(|created_at| pull_request.finished_after(created_at));
                Some(LinkedPullRequest {
                    folder: folder.path.clone(),
                    thread_branch: folder.thread_branch.clone(),
                    pull_request,
                    link_source,
                    is_finished,
                })
            })
            .collect()
    }

    /// The latest state of a pull request the store follows: one a view
    /// asked for with [`Self::view_pull_request`], a branch's, or a Linked
    /// Pull Request.
    pub fn pull_request(&self, key: &PullRequestKey) -> Option<PullRequest> {
        if let Some(pull_request) = self
            .link_lookups
            .get(key)
            .and_then(|lookup| lookup.pull_request.as_ref())
        {
            return Some(pull_request.clone());
        }
        self.branch_lookups.values().find_map(|lookup| {
            lookup
                .status
                .pull_request()
                .filter(|pull_request| pull_request.key == *key)
                .or_else(|| lookup.links.get(key))
                .cloned()
        })
    }

    /// Follows a pull request by its number while `viewer` exists, polling
    /// it while it is open, so [`Self::pull_request`] stays fresh even when
    /// no branch or Thread leads to it anymore.
    pub fn view_pull_request<T: 'static>(
        &mut self,
        key: PullRequestKey,
        viewer: &Entity<T>,
        cx: &mut Context<Self>,
    ) {
        let viewer_id = viewer.entity_id();
        let viewers = self.viewers.entry(key.clone()).or_default();
        if viewers.contains_key(&viewer_id) {
            return;
        }
        let subscription = cx.observe_release(viewer, move |this, _, cx| {
            if let Some(viewers) = this.viewers.get_mut(&key) {
                viewers.remove(&viewer_id);
                if viewers.is_empty() {
                    this.viewers.remove(&key);
                }
            }
            this.sync_lookups(cx);
        });
        viewers.insert(viewer_id, subscription);
        self.sync_lookups(cx);
    }

    /// The unarchived Threads that have the pull request as a Linked Pull
    /// Request, by title.
    pub fn linked_threads(&self, key: &PullRequestKey, cx: &App) -> Vec<LinkedThread> {
        let mut linked_threads = self
            .threads
            .iter()
            .flat_map(|(thread_id, thread)| {
                self.linked_pull_requests(*thread_id, cx)
                    .into_iter()
                    .filter(|linked| linked.pull_request.key == *key)
                    .map(|linked| LinkedThread {
                        thread_id: *thread_id,
                        title: thread.metadata.display_title(),
                        folder: linked.folder,
                    })
            })
            .collect::<Vec<_>>();
        linked_threads.sort_by(|a, b| a.title.cmp(&b.title).then(a.folder.cmp(&b.folder)));
        linked_threads
    }

    /// The Review Conversations and PR Comments of a pull request a view
    /// follows, once read. Refreshed with the pull request.
    pub fn discussion(&self, key: &PullRequestKey) -> Option<&PullRequestDiscussion> {
        self.link_lookups.get(key)?.discussion.as_ref()
    }

    /// The checks of a pull request a view follows, once read, with the log
    /// tails of failed GitHub Actions jobs. Refreshed with the pull request.
    pub fn checks(&self, key: &PullRequestKey) -> Option<&PullRequestChecks> {
        self.link_lookups.get(key)?.checks.as_ref()
    }

    /// The "Fix with agent" hand-off: reads the pull request's checks now,
    /// with the log tails of failed GitHub Actions jobs, and asks the agent
    /// to fix the failures. `repository_name` and `folder` name the local
    /// repository; a New Thread starts in `folder`. Fails with a message for
    /// the user, such as when no check failed.
    pub fn fix_checks_hand_off(
        &self,
        key: &PullRequestKey,
        repository_name: SharedString,
        folder: PathBuf,
        cx: &Context<Self>,
    ) -> Task<Result<HandOff>> {
        let client = self.client.clone();
        let key = key.clone();
        cx.spawn(async move |this, cx| {
            let host = &key.repository.host;
            let token = client.token(host, cx).await.with_context(|| {
                format!("No GitHub token for {host} was found on this computer. Sign in to {host} first.")
            })?;
            let checks = client
                .checks(&key, &token)
                .await
                .context("Couldn't read the checks from GitHub")?
                .with_context(|| {
                    format!(
                        "GitHub has no pull request {}/{}#{} that your token can see.",
                        key.repository.owner, key.repository.name, key.number
                    )
                })?;
            let failed = checks.failed().cloned().collect::<Vec<_>>();
            if failed.is_empty() {
                anyhow::bail!(
                    "No checks failed on {}/{}#{}.",
                    key.repository.owner,
                    key.repository.name,
                    key.number
                );
            }
            let message = fix_checks_message(&FixChecks {
                repository_name,
                folder: folder.clone(),
                key: key.clone(),
                branch: checks.head_ref_name.clone(),
                failed,
            });
            this.update(cx, |this, cx| {
                if let Some(lookup) = this.link_lookups.get_mut(&key)
                    && this.viewers.contains_key(&key)
                    && lookup.checks.as_ref() != Some(&checks)
                {
                    lookup.checks = Some(checks);
                    cx.notify();
                }
                this.pull_request_hand_off(&key, folder, message, cx)
            })
        })
    }

    /// Posts a reply to a Review Conversation, then reads the pull request
    /// again. Fails with a message for the user, such as when the
    /// conversation is gone or the token isn't allowed to reply.
    pub fn reply_to_review_conversation(
        &mut self,
        key: &PullRequestKey,
        conversation_id: SharedString,
        body: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let body = body.trim().to_string();
        if body.is_empty() {
            return Task::ready(Err(anyhow!("The reply is empty.")));
        }
        self.edit_review_conversation(
            key.clone(),
            conversation_id,
            ReviewConversationEdit::Reply(body),
            cx,
        )
    }

    /// Resolves or unresolves a Review Conversation, then reads the pull
    /// request again, which updates its unresolved count everywhere.
    pub fn set_review_conversation_resolved(
        &mut self,
        key: &PullRequestKey,
        conversation_id: SharedString,
        resolved: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.edit_review_conversation(
            key.clone(),
            conversation_id,
            ReviewConversationEdit::SetResolved(resolved),
            cx,
        )
    }

    fn edit_review_conversation(
        &mut self,
        key: PullRequestKey,
        conversation_id: SharedString,
        edit: ReviewConversationEdit,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if !self.enabled {
            return Task::ready(Err(anyhow!("The GitHub integration is turned off.")));
        }
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let host = key.repository.host.clone();
            let token = client
                .token(&host, cx)
                .await
                .with_context(|| format!("Zed has no GitHub token for {host}."))?;
            let result = match edit {
                ReviewConversationEdit::Reply(body) => {
                    client
                        .reply_to_review_conversation(&host, &conversation_id, &body, &token)
                        .await
                }
                ReviewConversationEdit::SetResolved(resolved) => {
                    client
                        .set_review_conversation_resolved(&host, &conversation_id, resolved, &token)
                        .await
                }
            };
            // Also after an error: the conversation may be gone or changed on GitHub.
            this.update(cx, |this, cx| this.pull_request_edited(&key, cx))?;
            result
        })
    }

    fn pull_request_edited(&mut self, key: &PullRequestKey, cx: &mut Context<Self>) {
        self.start_link_refresh(key.clone(), RefreshReason::Edited, cx);
        let branch_keys = self
            .branch_lookups
            .iter()
            .filter(|(_, lookup)| {
                lookup
                    .status
                    .pull_request()
                    .is_some_and(|pull_request| pull_request.key == *key)
                    || lookup.links.contains_key(key)
            })
            .map(|(branch_key, _)| branch_key.clone())
            .collect::<Vec<_>>();
        for branch_key in branch_keys {
            self.start_refresh(branch_key, RefreshReason::Edited, cx);
        }
    }

    /// The open repositories the pull request belongs to: those whose branch
    /// has it, then those with a remote on its repository or its head
    /// repository. Files of its Review Conversations open there.
    pub fn repositories_for(&self, key: &PullRequestKey, cx: &App) -> Vec<Entity<Repository>> {
        let head_repository = self
            .pull_request(key)
            .and_then(|pull_request| pull_request.head_repository);
        let belongs = |repository: &GitHubRepository| {
            repository.same_as(&key.repository)
                || head_repository
                    .as_ref()
                    .is_some_and(|head_repository| head_repository.same_as(repository))
        };
        let registry = GitHostingProviderRegistry::try_global(cx);
        let mut found = Vec::new();
        for (repository_id, tracked) in &self.repositories {
            let Some(repository) = tracked.repository.upgrade() else {
                continue;
            };
            let has_it = self.branch_lookups.iter().any(|(branch_key, lookup)| {
                branch_key.repository_id == *repository_id
                    && (lookup
                        .status
                        .pull_request()
                        .is_some_and(|pull_request| pull_request.key == *key)
                        || lookup.links.contains_key(key))
            });
            let snapshot = repository.read(cx);
            let has_remote = tracked
                .remote_urls
                .iter()
                .flat_map(|remote_urls| remote_urls.by_name.values().cloned())
                .chain(snapshot.remote_origin_url.clone())
                .chain(snapshot.remote_upstream_url.clone())
                .any(|url| {
                    github_repository(&url, registry.clone())
                        .is_some_and(|repository| belongs(&repository))
                });
            if has_it || has_remote {
                found.push((has_it, repository));
            }
        }
        found.sort_by_key(|(has_it, _)| !*has_it);
        found
            .into_iter()
            .map(|(_, repository)| repository)
            .collect()
    }

    /// The Thread's Thread Branch in one of its folders.
    pub fn thread_branch(&self, thread_id: ThreadId, folder: &Path) -> Option<SharedString> {
        self.threads
            .get(&thread_id)?
            .folder(folder)?
            .thread_branch
            .clone()
    }

    /// Makes a pull request the Linked Pull Request of a Thread folder,
    /// replacing any link it had.
    pub fn link_pull_request(
        &mut self,
        thread_id: ThreadId,
        folder: &Path,
        key: PullRequestKey,
        source: LinkSource,
        cx: &mut Context<Self>,
    ) {
        if let Some(sent) = self.set_link(thread_id, folder, key, source, cx) {
            sent.detach_and_log_err(cx);
        }
    }

    /// Links the pull request, and gives the task sending the link to the
    /// Thread's Host, for a Thread that runs in one.
    fn set_link(
        &mut self,
        thread_id: ThreadId,
        folder: &Path,
        key: PullRequestKey,
        source: LinkSource,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<()>>> {
        let thread_folder = self
            .threads
            .get_mut(&thread_id)
            .and_then(|thread| thread.folder_mut(folder))?;
        // Read it again even if a refresh read it before, when it was linked differently.
        for lookup in self.branch_lookups.values_mut() {
            lookup.checked_links.remove(&key);
        }
        thread_folder.link = Some(Link { key, source });
        self.db_writes
            .unbounded_send(DatabaseWrite::SaveFolder(thread_id, thread_folder.clone()))
            .log_err();
        let sent = self.send_link_to_host(thread_id, folder, cx);
        self.sync_lookups(cx);
        cx.notify();
        sent
    }

    /// Links a pull request the user chose to a Thread folder, after reading
    /// it from GitHub, so it is shown at once. A link set by hand is never
    /// replaced or dropped automatically.
    pub fn link_pull_request_by_hand(
        &mut self,
        thread_id: ThreadId,
        folder: PathBuf,
        key: PullRequestKey,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if let Err(error) = self.ensure_host_reachable(thread_id, cx) {
            return Task::ready(Err(error));
        }
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let host = key.repository.host.clone();
            let Some(token) = client.token(&host, cx).await else {
                anyhow::bail!(
                    "No GitHub token for {host} was found on this computer. Sign in to {host} first."
                );
            };
            let Some(pull_request) = client.pull_request(&key, &token).await? else {
                anyhow::bail!(
                    "GitHub has no pull request {}/{}#{} that your token can see.",
                    key.repository.owner,
                    key.repository.name,
                    key.number
                );
            };
            let sent_to_host = this.update(cx, |this, cx| {
                let thread = this.threads.get_mut(&thread_id)?;
                if let Some(thread_folder) = thread.folder_mut(&folder)
                    && thread_folder.unlinked.contains(&key)
                {
                    thread_folder.unlinked.retain(|unlinked| *unlinked != key);
                    this.db_writes
                        .unbounded_send(DatabaseWrite::SaveUnlinked(
                            thread_id,
                            thread_folder.path.clone(),
                            thread_folder.unlinked.clone(),
                        ))
                        .log_err();
                }
                let sent_to_host =
                    this.set_link(thread_id, &folder, key.clone(), LinkSource::SetByHand, cx);
                let Some(thread) = this.threads.get(&thread_id) else {
                    return sent_to_host;
                };
                let folder_lookup = thread
                    .folder(&folder)
                    .map(|thread_folder| this.folder_lookup(&thread.metadata, thread_folder, cx));
                match folder_lookup {
                    Some(FolderLookup::Branch(lookup_key)) => {
                        if let Some(lookup) = this.branch_lookups.get_mut(&lookup_key) {
                            lookup.links.insert(key.clone(), pull_request);
                            lookup.checked_links.insert(key);
                        }
                    }
                    Some(FolderLookup::Link(_)) => {
                        if let Some(lookup) = this.link_lookups.get_mut(&key) {
                            lookup.pull_request = Some(pull_request);
                        }
                    }
                    Some(FolderLookup::None) | None => {}
                }
                cx.notify();
                sent_to_host
            })?;
            if let Some(sent_to_host) = sent_to_host {
                sent_to_host.await?;
            }
            Ok(())
        })
    }

    /// Removes a pull request shown for a Thread folder, linked or not, and
    /// remembers it, so it is never linked to that folder automatically again.
    pub fn unlink_pull_request(
        &mut self,
        thread_id: ThreadId,
        folder: &Path,
        key: &PullRequestKey,
        cx: &mut Context<Self>,
    ) {
        let Some(thread_folder) = self
            .threads
            .get_mut(&thread_id)
            .and_then(|thread| thread.folder_mut(folder))
        else {
            return;
        };
        if thread_folder
            .link
            .as_ref()
            .is_some_and(|link| link.key == *key)
        {
            thread_folder.link = None;
            self.db_writes
                .unbounded_send(DatabaseWrite::SaveFolder(thread_id, thread_folder.clone()))
                .log_err();
        }
        if !thread_folder.unlinked.contains(key) {
            thread_folder.unlinked.push(key.clone());
            self.db_writes
                .unbounded_send(DatabaseWrite::SaveUnlinked(
                    thread_id,
                    thread_folder.path.clone(),
                    thread_folder.unlinked.clone(),
                ))
                .log_err();
        }
        self.send_unlink_to_host(thread_id, folder, key, cx);
        if self
            .watch_status(key)
            .is_some_and(|watch| watch.thread_id == thread_id)
        {
            self.stop_watch(key, crate::WatchStopReason::Unlinked, cx);
        }
        self.sync_lookups(cx);
        cx.notify();
    }

    /// The Thread's repository folders that a pull request can be linked to
    /// by hand, in the Thread's folder order, with the GitHub repository of
    /// each, once known.
    pub fn link_folders(&self, thread_id: ThreadId, cx: &App) -> Vec<LinkFolder> {
        let Some(thread) = self.threads.get(&thread_id) else {
            return Vec::new();
        };
        if !self.enabled || thread.metadata.archived {
            return Vec::new();
        }
        thread
            .folders
            .iter()
            .map(|folder| {
                let repository = match self.folder_lookup(&thread.metadata, folder, cx) {
                    FolderLookup::Branch(key) => self
                        .branch_lookups
                        .get(&key)
                        .and_then(|lookup| lookup.target.as_ref())
                        .map(|target| target.repository.clone()),
                    FolderLookup::Link(_) | FolderLookup::None => None,
                }
                .or_else(|| folder.link.as_ref().map(|link| link.key.repository.clone()));
                LinkFolder {
                    folder: folder.path.clone(),
                    repository,
                }
            })
            .collect()
    }

    /// The open pull requests of a repository and of its fork parent, most
    /// recently updated first, to pick one to link by hand.
    pub fn open_pull_requests(
        &self,
        repository: &GitHubRepository,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<PullRequestChoice>>> {
        let client = self.client.clone();
        let repository = repository.clone();
        cx.spawn(async move |_, cx| {
            let host = repository.host.clone();
            let Some(token) = client.token(&host, cx).await else {
                anyhow::bail!(
                    "No GitHub token for {host} was found on this computer. Sign in to {host} first."
                );
            };
            client.open_pull_requests(&repository, &token).await
        })
    }

    /// Call when a Zed window gains focus. Refreshes every pull request and
    /// re-reads remote URLs, at most once a minute.
    pub fn window_activated(&mut self, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        if self
            .last_focus_refresh
            .is_some_and(|last| now.duration_since(last) < FOCUS_REFRESH_INTERVAL)
        {
            return;
        }
        self.last_focus_refresh = Some(now);
        for tracked in self.repositories.values_mut() {
            tracked.remote_urls = None;
        }
        self.refresh_all(RefreshReason::Requested, cx);
    }

    /// Call when a Zed window becomes active or inactive. Timers pause while
    /// no Zed window is active and no Paired Device is connected.
    pub fn window_activation_changed(
        &mut self,
        window: WindowId,
        active: bool,
        cx: &mut Context<Self>,
    ) {
        let was_paused = self.timers_paused();
        let active_windows = self.active_windows.get_or_insert_default();
        if active {
            active_windows.insert(window);
        } else {
            active_windows.remove(&window);
        }
        if active {
            self.window_activated(cx);
        }
        if was_paused && !self.timers_paused() {
            self.run_due_timers(cx);
        }
    }

    /// Call when a Paired Device connects, or the last one disconnects.
    /// Timers keep running while one is connected, even with Zed unfocused.
    pub fn set_paired_device_connected(&mut self, connected: bool, cx: &mut Context<Self>) {
        let was_paused = self.timers_paused();
        self.paired_device_connected = connected;
        if was_paused && !self.timers_paused() {
            self.run_due_timers(cx);
        }
    }

    fn timers_paused(&self) -> bool {
        !self.paired_device_connected
            && self
                .active_windows
                .as_ref()
                .is_some_and(|active_windows| active_windows.is_empty())
    }

    fn run_due_timers(&mut self, cx: &mut Context<Self>) {
        let branch_keys = self
            .branch_lookups
            .iter_mut()
            .filter_map(|(key, lookup)| std::mem::take(&mut lookup.timer_due).then(|| key.clone()))
            .collect::<Vec<_>>();
        for key in branch_keys {
            self.start_refresh(key, RefreshReason::Requested, cx);
        }
        let link_keys = self
            .link_lookups
            .iter_mut()
            .filter_map(|(key, lookup)| std::mem::take(&mut lookup.timer_due).then(|| key.clone()))
            .collect::<Vec<_>>();
        for key in link_keys {
            self.start_link_refresh(key, RefreshReason::Requested, cx);
        }
    }

    /// Runs every timer due now or within `DUE_TOGETHER`, so polls that
    /// come due at about the same time read in one request.
    fn timers_fired(&mut self, cx: &mut Context<Self>) {
        let until = cx.background_executor().now() + DUE_TOGETHER;
        let branch_keys = self
            .branch_lookups
            .iter_mut()
            .filter(|(_, lookup)| {
                lookup
                    .timer_deadline
                    .is_some_and(|deadline| deadline <= until)
            })
            .map(|(key, lookup)| {
                lookup.timer_deadline = None;
                key.clone()
            })
            .collect::<Vec<_>>();
        let link_keys = self
            .link_lookups
            .iter_mut()
            .filter(|(_, lookup)| {
                lookup
                    .timer_deadline
                    .is_some_and(|deadline| deadline <= until)
            })
            .map(|(key, lookup)| {
                lookup.timer_deadline = None;
                key.clone()
            })
            .collect::<Vec<_>>();
        for key in branch_keys {
            self.branch_timer_fired(key, cx);
        }
        for key in link_keys {
            self.link_timer_fired(key, cx);
        }
        self.poll_due_watches(until, cx);
    }

    fn branch_timer_fired(&mut self, key: LookupKey, cx: &mut Context<Self>) {
        let shows_watched_pull_request = self.branch_lookups.get(&key).is_some_and(|lookup| {
            lookup
                .status
                .pull_request()
                .map(|pull_request| &pull_request.key)
                .into_iter()
                .chain(lookup.links.keys())
                .any(|key| self.watches_pull_request(key))
        });
        if self.timers_paused() && !shows_watched_pull_request {
            if let Some(lookup) = self.branch_lookups.get_mut(&key) {
                lookup.timer_due = true;
            }
        } else {
            self.start_refresh(key, RefreshReason::Requested, cx);
        }
    }

    fn link_timer_fired(&mut self, key: PullRequestKey, cx: &mut Context<Self>) {
        if self.timers_paused() && !self.watches_pull_request(&key) {
            if let Some(lookup) = self.link_lookups.get_mut(&key) {
                lookup.timer_due = true;
            }
        } else {
            self.start_link_refresh(key, RefreshReason::Requested, cx);
        }
    }

    /// Call after Zed pushed the repository's branch, so a pull request
    /// created for it shows up right away.
    pub fn repository_pushed(&mut self, repository: &Entity<Repository>, cx: &mut Context<Self>) {
        let Some(branch) = self
            .repositories
            .get(&repository.entity_id())
            .and_then(|tracked| tracked.checked_out.clone())
        else {
            return;
        };
        let key = LookupKey {
            repository_id: repository.entity_id(),
            branch,
        };
        // The push usually shows in the branch state first, which already
        // started a lookup after the push.
        if self
            .branch_lookups
            .get(&key)
            .is_some_and(|lookup| lookup.refresh.is_some() && lookup.refresh_is_push)
        {
            return;
        }
        self.push_detected(key, cx);
    }

    /// Looks the branch up right away and again after each of
    /// `PUSH_FOLLOW_UPS`, until an open pull request appears.
    fn push_detected(&mut self, key: LookupKey, cx: &mut Context<Self>) {
        self.start_refresh(key.clone(), RefreshReason::Pushed, cx);
        let Some(lookup) = self.branch_lookups.get_mut(&key) else {
            return;
        };
        lookup.follow_ups = Some(cx.spawn(async move |this, cx| {
            let mut waited = Duration::ZERO;
            for follow_up in PUSH_FOLLOW_UPS {
                cx.background_executor().timer(follow_up - waited).await;
                waited = follow_up;
                if this
                    .update(cx, |this, cx| {
                        this.start_refresh(key.clone(), RefreshReason::Requested, cx)
                    })
                    .is_err()
                {
                    return;
                }
            }
        }));
    }

    /// Looks up the Thread's branches that have nothing left to push, as the
    /// agent may have pushed or opened a pull request during its turn.
    fn turn_ended(&mut self, thread: &Entity<AcpThread>, cx: &mut Context<Self>) {
        let Some(thread_metadata) = ThreadMetadataStore::try_global(cx) else {
            return;
        };
        let thread = thread.read(cx);
        let agent_id = thread.connection().agent_id();
        let Some(thread_id) = thread_metadata
            .read(cx)
            .entries()
            .find(|metadata| {
                metadata.session_id.as_ref() == Some(thread.session_id())
                    && metadata.agent_id == agent_id
            })
            .map(|metadata| metadata.thread_id)
        else {
            return;
        };
        let Some(tracked) = self.threads.get(&thread_id) else {
            return;
        };
        if tracked.metadata.archived {
            return;
        }
        let keys = tracked
            .folders
            .iter()
            .filter_map(
                |folder| match self.folder_lookup(&tracked.metadata, folder, cx) {
                    FolderLookup::Branch(key) => Some(key),
                    FolderLookup::Link(_) | FolderLookup::None => None,
                },
            )
            .filter(|key| {
                self.branch_lookups
                    .get(key)
                    .is_some_and(|lookup| matches!(lookup.branch.pushed_state(), Some(Some(_))))
            })
            .collect::<Vec<_>>();
        for key in keys {
            self.start_refresh(key, RefreshReason::Requested, cx);
        }
    }

    /// Whether an unarchived Thread with a folder looked up by `lookup` was
    /// active within `activity`, by `max(updated_at, interacted_at)`.
    fn has_recent_thread(
        &self,
        lookup: &FolderLookup,
        activity: chrono::TimeDelta,
        cx: &App,
    ) -> bool {
        let since = Utc::now() - activity;
        self.threads.values().any(|thread| {
            !thread.metadata.archived
                && thread.metadata.updated_at.max(
                    thread
                        .metadata
                        .interacted_at
                        .unwrap_or(thread.metadata.updated_at),
                ) >= since
                && thread
                    .folders
                    .iter()
                    .any(|folder| self.folder_lookup(&thread.metadata, folder, cx) == *lookup)
        })
    }

    fn refresh_all(&mut self, reason: RefreshReason, cx: &mut Context<Self>) {
        let branch_keys = self.branch_lookups.keys().cloned().collect::<Vec<_>>();
        for key in branch_keys {
            self.start_refresh(key, reason, cx);
        }
        let link_keys = self.link_lookups.keys().cloned().collect::<Vec<_>>();
        for key in link_keys {
            self.start_link_refresh(key, reason, cx);
        }
    }

    /// The GitHub host of the repository's push remote, once the store has
    /// resolved it.
    pub fn github_host(&self, repository: &Entity<Repository>) -> Option<SharedString> {
        let key = LookupKey {
            repository_id: repository.entity_id(),
            branch: self
                .repositories
                .get(&repository.entity_id())?
                .checked_out
                .clone()?,
        };
        let target = self.branch_lookups.get(&key)?.target.as_ref()?;
        Some(target.repository.host.clone())
    }

    /// Whether the Create PR dialog can open pull requests for the
    /// repository: the integration is on and its `origin` or `upstream`
    /// remote is on GitHub.
    pub fn creates_pull_requests_for(&self, repository: &Entity<Repository>, cx: &App) -> bool {
        if !self.enabled {
            return false;
        }
        let snapshot = repository.read(cx);
        let registry = GitHostingProviderRegistry::try_global(cx);
        [&snapshot.remote_origin_url, &snapshot.remote_upstream_url]
            .into_iter()
            .flatten()
            .any(|url| github_repository(url, registry.clone()).is_some())
    }

    /// Whether the git panel offers Create PR for the checked-out branch:
    /// it pushes to GitHub, a token was found, it isn't the default branch
    /// and GitHub has no pull request for it.
    pub fn offers_create_pull_request(&self, repository: &Entity<Repository>, cx: &App) -> bool {
        self.branch_pull_request(repository) == BranchPullRequest::NoPullRequest
            && self.creates_pull_requests_for(repository, cx)
    }

    /// What the Create PR dialog starts with for the repository's checked-out
    /// branch: the push remote's GitHub repository and its fork parent, each
    /// with its branches, and the pull request template.
    pub fn pull_request_defaults(
        &mut self,
        repository: &Entity<Repository>,
        cx: &mut Context<Self>,
    ) -> Task<Result<PullRequestDefaults>> {
        let client = self.client.clone();
        let project = self.project_for_repository(repository);
        let repository = repository.clone();
        cx.spawn(async move |_, cx| {
            let (branch, needs_push, work_directory) = repository.read_with(cx, |snapshot, _| {
                (
                    local_branch(snapshot),
                    branch_needs_push(snapshot),
                    snapshot.work_directory_abs_path.clone(),
                )
            });
            let branch = branch.context("No branch is checked out.")?;
            let remote_urls = read_remote_urls(&repository, &branch, cx).await;
            let (remote_name, head) =
                push_destination(&repository, &branch, &remote_urls.by_name, cx)
                    .await
                    .context("The branch has no remote to push to.")?;
            let registry = cx.update(|cx| GitHostingProviderRegistry::try_global(cx));
            let own = remote_urls
                .by_name
                .get(&remote_name)
                .and_then(|url| github_repository(url, registry))
                .with_context(|| format!("The remote {remote_name} isn't on GitHub."))?;
            let token = client
                .token(&own.host, cx)
                .await
                .ok_or_else(|| CreatePullRequestError::MissingToken(own.host.clone()))?;
            let repository_info = client
                .repository_with_parent(&own, &token)
                .await?
                .ok_or_else(|| CreatePullRequestError::NotFound(own.clone()))?;

            let mut targets = vec![PullRequestTarget {
                repository: own.clone(),
                default_branch: repository_info.branches.default_branch,
                branches: repository_info.branches.branches,
                head: head.clone(),
                is_fork_parent: false,
            }];
            if let Some((parent, branches)) = repository_info.parent {
                targets.push(PullRequestTarget {
                    repository: parent,
                    default_branch: branches.default_branch,
                    branches: branches.branches,
                    head: format!("{}:{head}", own.owner).into(),
                    is_fork_parent: true,
                });
            }
            let template = match project {
                Some(project) => load_template(&project, &work_directory, cx).await,
                None => None,
            };
            Ok(PullRequestDefaults {
                branch: branch.name,
                needs_push,
                targets,
                template,
            })
        })
    }

    /// Opens a pull request for the repository's checked-out branch, pushing
    /// the branch first when it has no upstream. The Threads whose Thread
    /// Branch it is get it as their Linked Pull Request right away.
    pub fn create_pull_request(
        &mut self,
        repository: &Entity<Repository>,
        request: NewPullRequest,
        askpass: AskPassDelegate,
        cx: &mut Context<Self>,
    ) -> Task<Result<PullRequest, CreatePullRequestError>> {
        let client = self.client.clone();
        let repository = repository.clone();
        cx.spawn(async move |this, cx| {
            let (branch, needs_push) = repository.read_with(cx, |snapshot, _| {
                (local_branch(snapshot), branch_needs_push(snapshot))
            });
            let branch = branch
                .ok_or_else(|| CreatePullRequestError::Other("No branch is checked out.".into()))?;
            if needs_push {
                let remote_urls = read_remote_urls(&repository, &branch, cx).await;
                let (remote_name, remote_branch) =
                    push_destination(&repository, &branch, &remote_urls.by_name, cx)
                        .await
                        .ok_or_else(|| {
                            CreatePullRequestError::Push(
                                "The branch has no remote to push to.".into(),
                            )
                        })?;
                let push = repository.update(cx, |repository, cx| {
                    repository.push(
                        branch.name.clone(),
                        remote_branch,
                        remote_name.into(),
                        Some(PushOptions::SetUpstream),
                        askpass,
                        cx,
                    )
                });
                match push.await {
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => {
                        return Err(CreatePullRequestError::Push(format!("{error:#}")));
                    }
                    Err(_) => {
                        return Err(CreatePullRequestError::Push(
                            "The push was canceled.".into(),
                        ));
                    }
                }
            }

            let token = client
                .token(&request.target.host, cx)
                .await
                .ok_or_else(|| CreatePullRequestError::MissingToken(request.target.host.clone()))?;
            let pull_request = client.create_pull_request(&request, &token).await?;
            this.update(cx, |this, cx| {
                this.pull_request_created(&repository, &branch.name, pull_request.clone(), cx)
            })
            .ok();
            Ok(pull_request)
        })
    }

    /// Links a pull request created from Zed to the Thread folders on its
    /// branch, except those with a link set by hand, and shows it at once.
    fn pull_request_created(
        &mut self,
        repository: &Entity<Repository>,
        branch: &SharedString,
        pull_request: PullRequest,
        cx: &mut Context<Self>,
    ) {
        let key = LookupKey {
            repository_id: repository.entity_id(),
            branch: branch.clone(),
        };
        let folders_on_branch = self
            .threads
            .iter()
            .filter(|(_, thread)| !thread.metadata.archived)
            .flat_map(|(thread_id, thread)| {
                thread
                    .folders
                    .iter()
                    .enumerate()
                    .filter(|(_, folder)| {
                        folder
                            .link
                            .as_ref()
                            .is_none_or(|link| link.source != LinkSource::SetByHand)
                            && self.folder_lookup(&thread.metadata, folder, cx)
                                == FolderLookup::Branch(key.clone())
                    })
                    .map(|(index, _)| (*thread_id, index))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        let mut linked = Vec::new();
        for (thread_id, index) in folders_on_branch {
            let Some(folder) = self
                .threads
                .get_mut(&thread_id)
                .and_then(|thread| thread.folders.get_mut(index))
            else {
                continue;
            };
            folder.link = Some(Link {
                key: pull_request.key.clone(),
                source: LinkSource::CreatedInZed,
            });
            self.db_writes
                .unbounded_send(DatabaseWrite::SaveFolder(thread_id, folder.clone()))
                .log_err();
            linked.push((thread_id, folder.path.clone()));
        }
        self.send_links_to_host(linked, cx);
        if let Some(lookup) = self.branch_lookups.get_mut(&key) {
            lookup
                .links
                .insert(pull_request.key.clone(), pull_request.clone());
            lookup.checked_links.insert(pull_request.key.clone());
            lookup.status = BranchPullRequest::PullRequest(pull_request);
        }
        // A lookup that started before the pull request existed would hide it again.
        self.start_refresh(key, RefreshReason::Pushed, cx);
        cx.notify();
    }

    /// The Thread's repository folders whose Thread Branch GitHub has no pull
    /// request for, in the Thread's folder order, so Create PR can be offered.
    pub fn folders_without_pull_request(&self, thread_id: ThreadId, cx: &App) -> Vec<PathBuf> {
        let Some(thread) = self.threads.get(&thread_id) else {
            return Vec::new();
        };
        if !self.enabled || thread.metadata.archived {
            return Vec::new();
        }
        thread
            .folders
            .iter()
            .filter(|folder| folder.link.is_none())
            .filter(
                |folder| match self.folder_lookup(&thread.metadata, folder, cx) {
                    FolderLookup::Branch(key) => self
                        .branch_lookups
                        .get(&key)
                        .is_some_and(|lookup| lookup.status == BranchPullRequest::NoPullRequest),
                    FolderLookup::Link(_) | FolderLookup::None => false,
                },
            )
            .map(|folder| folder.path.clone())
            .collect()
    }

    /// A hand-off about a pull request, offered to the Threads it is the
    /// Linked Pull Request of. `folder` is where a New Thread starts.
    pub fn pull_request_hand_off(
        &self,
        key: &PullRequestKey,
        folder: PathBuf,
        message: String,
        cx: &App,
    ) -> HandOff {
        let threads = self
            .linked_threads(key, cx)
            .into_iter()
            .filter_map(|linked| self.hand_off_thread(linked.thread_id, linked.folder))
            .collect();
        self.hand_off(
            HandOffSubject::PullRequest(key.clone()),
            folder,
            message,
            threads,
        )
    }

    /// The "Send to agent" hand-off for Review Conversations and PR Comments
    /// of a pull request, offered to its Linked Threads. Each Thread's message
    /// names its own folder. A New Thread starts in the folder of the Thread
    /// offered first, else in `fallback_folder`, such as the pull request's
    /// repository in the window. `None` when there is neither.
    pub fn send_to_agent_hand_off(
        &self,
        key: &PullRequestKey,
        items: &[DiscussionItem],
        fallback_folder: Option<PathBuf>,
        cx: &App,
    ) -> Option<HandOff> {
        let mut hand_off = self.pull_request_hand_off(key, PathBuf::new(), String::new(), cx);
        hand_off.folder = hand_off
            .threads
            .first()
            .map(|thread| thread.folder.clone())
            .or(fallback_folder)?;
        hand_off.message = self.send_to_agent_message(key, &hand_off.folder, items, cx);
        for thread in &mut hand_off.threads {
            thread.message = Some(self.send_to_agent_message(key, &thread.folder, items, cx));
        }
        Some(hand_off)
    }

    /// The "Send to agent" message for Review Conversations and PR Comments
    /// of a pull request, for the agent of a Thread working in `folder`.
    pub fn send_to_agent_message(
        &self,
        key: &PullRequestKey,
        folder: &Path,
        items: &[DiscussionItem],
        cx: &App,
    ) -> String {
        let repository_name = self.repository_name(key, folder, cx);
        discussion_message(&repository_name, folder, key, items)
    }

    /// The name of the local repository at `folder`, else of the pull
    /// request's repository on GitHub.
    fn repository_name(&self, key: &PullRequestKey, folder: &Path, cx: &App) -> SharedString {
        self.repository_for_path(folder)
            .map(|repository| repository.read(cx).display_name())
            .unwrap_or_else(|| key.repository.name.clone())
    }

    /// The Thread's folder that has the pull request as its Linked Pull
    /// Request. Fails with a message for the user when none has.
    pub fn linked_folder(
        &self,
        thread_id: ThreadId,
        key: &PullRequestKey,
        cx: &App,
    ) -> Result<PathBuf> {
        self.linked_pull_requests(thread_id, cx)
            .into_iter()
            .find(|linked| linked.pull_request.key == *key)
            .map(|linked| linked.folder)
            .ok_or_else(|| {
                anyhow!(
                    "{}/{}#{} isn't linked to this Thread.",
                    key.repository.owner,
                    key.repository.name,
                    key.number
                )
            })
    }

    /// The "Send to agent" message for the unresolved Review Conversations of
    /// one of a Thread's Linked Pull Requests, as its badge sends them.
    pub fn unresolved_review_conversations_message(
        &mut self,
        thread_id: ThreadId,
        key: &PullRequestKey,
        cx: &mut Context<Self>,
    ) -> Task<Result<String>> {
        let folder = match self.linked_folder(thread_id, key, cx) {
            Ok(folder) => folder,
            Err(error) => return Task::ready(Err(error)),
        };
        let discussion = self.read_discussion(key, cx);
        let key = key.clone();
        cx.spawn(async move |this, cx| {
            let discussion = discussion.await?;
            let items = discussion
                .review_conversations
                .into_iter()
                .filter(|conversation| !conversation.is_resolved)
                .map(DiscussionItem::ReviewConversation)
                .collect::<Vec<_>>();
            anyhow::ensure!(
                !items.is_empty(),
                "{}/{}#{} has no unresolved Review Conversations.",
                key.repository.owner,
                key.repository.name,
                key.number
            );
            this.read_with(cx, |this, cx| {
                this.send_to_agent_message(&key, &folder, &items, cx)
            })
        })
    }

    /// The Review Conversations and PR Comments of a pull request: the ones a
    /// view follows, else read from GitHub now.
    pub fn read_discussion(
        &mut self,
        key: &PullRequestKey,
        cx: &mut Context<Self>,
    ) -> Task<Result<PullRequestDiscussion>> {
        if let Some(discussion) = self.discussion(key) {
            return Task::ready(Ok(discussion.clone()));
        }
        if !self.enabled {
            return Task::ready(Err(anyhow!("The GitHub integration is turned off.")));
        }
        let client = self.client.clone();
        let key = key.clone();
        cx.spawn(async move |_, cx| {
            let host = key.repository.host.clone();
            let token = client
                .token(&host, cx)
                .await
                .with_context(|| format!("Zed has no GitHub token for {host}."))?;
            client.discussion(&key, &token).await.with_context(|| {
                format!(
                    "Couldn't read the Review Conversations of {}/{}#{}",
                    key.repository.owner, key.repository.name, key.number
                )
            })
        })
    }

    /// The "Send to agent" message for chosen Review Conversations and PR
    /// Comments of one of a Thread's Linked Pull Requests, by ID. They come
    /// in the order the PR tab lists them: Review Conversations by file, then
    /// PR Comments. Fails when an ID isn't on the pull request.
    pub fn discussion_items_message(
        &mut self,
        thread_id: ThreadId,
        key: &PullRequestKey,
        review_conversation_ids: Vec<SharedString>,
        pr_comment_ids: Vec<SharedString>,
        cx: &mut Context<Self>,
    ) -> Task<Result<String>> {
        let folder = match self.linked_folder(thread_id, key, cx) {
            Ok(folder) => folder,
            Err(error) => return Task::ready(Err(error)),
        };
        let discussion = self.read_discussion(key, cx);
        let key = key.clone();
        cx.spawn(async move |this, cx| {
            let discussion = discussion.await?;
            let conversations = discussion
                .review_conversations_by_file()
                .into_iter()
                .flat_map(|file| file.review_conversations)
                .filter(|conversation| review_conversation_ids.contains(&conversation.id));
            let comments = discussion
                .pr_comments
                .iter()
                .filter(|comment| pr_comment_ids.contains(&comment.id))
                .cloned();
            let items = conversations
                .map(DiscussionItem::ReviewConversation)
                .chain(comments.map(DiscussionItem::PrComment))
                .collect::<Vec<_>>();
            let missing = review_conversation_ids
                .iter()
                .find(|id| {
                    !discussion
                        .review_conversations
                        .iter()
                        .any(|conversation| conversation.id == **id)
                })
                .or_else(|| {
                    pr_comment_ids.iter().find(|id| {
                        !discussion
                            .pr_comments
                            .iter()
                            .any(|comment| comment.id == **id)
                    })
                });
            if let Some(id) = missing {
                anyhow::bail!(
                    "{}/{}#{} has nothing with the ID {id}. It may have been deleted.",
                    key.repository.owner,
                    key.repository.name,
                    key.number
                );
            }
            anyhow::ensure!(
                !items.is_empty(),
                "Choose Review Conversations or PR Comments to send."
            );
            this.read_with(cx, |this, cx| {
                this.send_to_agent_message(&key, &folder, &items, cx)
            })
        })
    }

    /// The checks of a pull request: the ones a view follows, else read from
    /// GitHub now, with the log tails of failed GitHub Actions jobs.
    pub fn read_checks(
        &self,
        key: &PullRequestKey,
        cx: &Context<Self>,
    ) -> Task<Result<PullRequestChecks>> {
        if let Some(checks) = self.checks(key) {
            return Task::ready(Ok(checks.clone()));
        }
        if !self.enabled {
            return Task::ready(Err(anyhow!("The GitHub integration is turned off.")));
        }
        let client = self.client.clone();
        let key = key.clone();
        cx.spawn(async move |_, cx| {
            let host = key.repository.host.clone();
            let token = client
                .token(&host, cx)
                .await
                .with_context(|| format!("Zed has no GitHub token for {host}."))?;
            client
                .checks(&key, &token)
                .await
                .context("Couldn't read the checks from GitHub")?
                .with_context(|| {
                    format!(
                        "GitHub has no pull request {}/{}#{} that your token can see.",
                        key.repository.owner, key.repository.name, key.number
                    )
                })
        })
    }

    /// The "Fix with agent" message for one of a Thread's Linked Pull
    /// Requests, naming the Thread's folder, as Fix with Agent hands it off.
    pub fn thread_fix_checks_message(
        &self,
        thread_id: ThreadId,
        key: &PullRequestKey,
        cx: &Context<Self>,
    ) -> Task<Result<String>> {
        let folder = match self.linked_folder(thread_id, key, cx) {
            Ok(folder) => folder,
            Err(error) => return Task::ready(Err(error)),
        };
        let repository_name = self.repository_name(key, &folder, cx);
        let hand_off = self.fix_checks_hand_off(key, repository_name, folder, cx);
        cx.background_spawn(async move { Ok(hand_off.await?.message) })
    }

    /// The "Write description with agent" hand-off for the pull request the
    /// Create PR dialog would open, offered to the Threads whose Thread
    /// Branch is the repository's checked-out branch.
    pub fn write_description_hand_off(
        &self,
        repository: &Entity<Repository>,
        request: &NewPullRequest,
        cx: &App,
    ) -> Option<HandOff> {
        let snapshot = repository.read(cx);
        let folder = snapshot.work_directory_abs_path.to_path_buf();
        let branch = snapshot.branch.as_ref()?.name().to_string();
        let lookup_key = LookupKey {
            repository_id: repository.entity_id(),
            branch: branch.clone().into(),
        };
        let threads = self
            .threads
            .iter()
            .filter(|(_, thread)| !thread.metadata.archived)
            .filter_map(|(thread_id, thread)| {
                let folder = thread.folders.iter().find(|folder| {
                    self.folder_lookup(&thread.metadata, folder, cx)
                        == FolderLookup::Branch(lookup_key.clone())
                })?;
                self.hand_off_thread(*thread_id, folder.path.clone())
            })
            .collect();
        let existing = self
            .branch_pull_request(repository)
            .pull_request()
            .filter(|pull_request| {
                pull_request.state.is_open() && pull_request.key.repository.same_as(&request.target)
            })
            .map(|pull_request| (pull_request.key.number, pull_request.body.clone()));
        let message = write_description_message(&WriteDescription {
            repository_name: snapshot.display_name(),
            folder: folder.clone(),
            branch: branch.into(),
            target: request.target.clone(),
            head: request.head.clone(),
            base: request.base.clone(),
            draft: request.draft,
            existing,
        });
        let subject = HandOffSubject::NewPullRequest {
            repository: request.target.clone(),
            head: request.head.clone(),
        };
        Some(self.hand_off(subject, folder, message, threads))
    }

    /// Remembers the Thread the user chose for a hand-off, so it is offered
    /// first next time, also after a restart.
    pub fn remember_hand_off_thread(
        &mut self,
        subject: &HandOffSubject,
        thread_id: ThreadId,
        cx: &mut Context<Self>,
    ) {
        let key = subject.storage_key();
        if self.hand_off_threads.get(&key) == Some(&thread_id) {
            return;
        }
        self.hand_off_threads.insert(key, thread_id);
        self.db_writes
            .unbounded_send(DatabaseWrite::SaveHandOffThread(subject.clone(), thread_id))
            .log_err();
        cx.notify();
    }

    fn hand_off(
        &self,
        subject: HandOffSubject,
        folder: PathBuf,
        message: String,
        mut threads: Vec<HandOffThread>,
    ) -> HandOff {
        let remembered = self.hand_off_threads.get(&subject.storage_key()).copied();
        sort_hand_off_threads(&mut threads, remembered);
        HandOff {
            subject,
            folder,
            message,
            threads,
        }
    }

    fn hand_off_thread(&self, thread_id: ThreadId, folder: PathBuf) -> Option<HandOffThread> {
        let metadata = &self.threads.get(&thread_id)?.metadata;
        Some(HandOffThread {
            thread_id,
            title: metadata.display_title(),
            agent_id: metadata.agent_id.clone(),
            folder,
            last_active: metadata
                .interacted_at
                .map_or(metadata.updated_at, |interacted_at| {
                    interacted_at.max(metadata.updated_at)
                }),
            message: None,
        })
    }

    /// The open repository that contains `path`, preferring the innermost one.
    pub fn repository_for_path(&self, path: &Path) -> Option<Entity<Repository>> {
        self.repositories
            .values()
            .filter(|tracked| path.starts_with(&tracked.work_directory))
            .max_by_key(|tracked| tracked.work_directory.components().count())
            .and_then(|tracked| tracked.repository.upgrade())
    }

    fn project_for_repository(&self, repository: &Entity<Repository>) -> Option<Entity<Project>> {
        let tracked = self.repositories.get(&repository.entity_id())?;
        self.git_stores
            .get(&tracked.git_store_id)?
            .project
            .upgrade()
    }

    /// Saves `token` for `host` in the keychain, where it takes precedence
    /// over environment variables and `gh`, and looks up again every pull
    /// request on that host. Fails when the keychain can't be written, such
    /// as on Linux without a Secret Service keyring.
    pub fn sign_in(&mut self, host: &str, token: &str, cx: &mut Context<Self>) -> Task<Result<()>> {
        let host = match crate::client::parse_host(host) {
            Ok(host) => host,
            Err(error) => return Task::ready(Err(error)),
        };
        let token = token.to_string();
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            client.save_token(&host, &token, cx).await?;
            this.update(cx, |this, cx| this.token_changed(&host, cx))
        })
    }

    /// Deletes the token saved for `host`, so lookups fall back to
    /// environment variables and `gh`.
    pub fn sign_out(&mut self, host: &str, cx: &mut Context<Self>) -> Task<Result<()>> {
        let host = match crate::client::parse_host(host) {
            Ok(host) => host,
            Err(error) => return Task::ready(Err(error)),
        };
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            client.delete_token(&host, cx).await?;
            this.update(cx, |this, cx| this.token_changed(&host, cx))
        })
    }

    fn token_changed(&mut self, host: &SharedString, cx: &mut Context<Self>) {
        let branch_keys = self
            .branch_lookups
            .iter()
            .filter(|(_, lookup)| {
                lookup
                    .target
                    .as_ref()
                    .is_none_or(|target| target.repository.host == *host)
            })
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        for key in branch_keys {
            self.start_refresh(key, RefreshReason::TokenChanged, cx);
        }
        let link_keys = self
            .link_lookups
            .keys()
            .filter(|key| key.repository.host == *host)
            .cloned()
            .collect::<Vec<_>>();
        for key in link_keys {
            self.start_link_refresh(key, RefreshReason::TokenChanged, cx);
        }
    }

    fn settings_changed(&mut self, cx: &mut Context<Self>) {
        let enabled = GitHubSettings::get_global(cx).github_integration;
        if enabled == self.enabled {
            return;
        }
        self.enabled = enabled;
        for lookup in self.branch_lookups.values_mut() {
            lookup.target = None;
            lookup.refresh = None;
            lookup.timer = None;
            lookup.timer_due = false;
            lookup.follow_ups = None;
        }
        for lookup in self.link_lookups.values_mut() {
            lookup.refresh = None;
            lookup.timer = None;
            lookup.timer_due = false;
        }
        self.refresh_all(RefreshReason::BranchChanged, cx);
        cx.notify();
    }

    fn track_git_store(
        &mut self,
        project: WeakEntity<Project>,
        git_store: Entity<GitStore>,
        cx: &mut Context<Self>,
    ) {
        let git_store_id = git_store.entity_id();
        if self.git_stores.contains_key(&git_store_id) {
            return;
        }
        let subscriptions = vec![
            cx.subscribe(&git_store, |this, git_store, event, cx| match event {
                GitStoreEvent::RepositoryAdded
                | GitStoreEvent::RepositoryRemoved(_)
                | GitStoreEvent::RepositoryUpdated(
                    _,
                    RepositoryEvent::HeadChanged | RepositoryEvent::BranchListChanged,
                    _,
                ) => this.sync_git_store(&git_store, cx),
                _ => {}
            }),
            cx.observe_release(&git_store, move |this, _, cx| {
                this.git_stores.remove(&git_store_id);
                this.repositories
                    .retain(|_, tracked| tracked.git_store_id != git_store_id);
                this.sync_lookups(cx);
            }),
        ];
        self.git_stores.insert(
            git_store_id,
            TrackedGitStore {
                project,
                _subscriptions: subscriptions,
            },
        );
        self.sync_git_store(&git_store, cx);
    }

    fn sync_git_store(&mut self, git_store: &Entity<GitStore>, cx: &mut Context<Self>) {
        let git_store_id = git_store.entity_id();
        let repositories = git_store
            .read(cx)
            .repositories()
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let current_ids = repositories
            .iter()
            .map(|repository| repository.entity_id())
            .collect::<HashSet<_>>();
        self.repositories
            .retain(|id, tracked| tracked.git_store_id != git_store_id || current_ids.contains(id));

        for repository in repositories {
            let snapshot = repository.read(cx);
            let work_directory = snapshot.work_directory_abs_path.clone();
            let checked_out = snapshot
                .branch
                .as_ref()
                .map(|branch| SharedString::from(branch.name().to_string()));
            let tracked = self
                .repositories
                .entry(repository.entity_id())
                .or_insert_with(|| TrackedRepository {
                    repository: repository.downgrade(),
                    git_store_id,
                    work_directory: work_directory.clone(),
                    checked_out: None,
                    remote_urls: None,
                });
            tracked.work_directory = work_directory;
            tracked.checked_out = checked_out;
        }
        self.sync_lookups(cx);
    }

    /// Starts looking up every branch that is checked out or is the Thread
    /// Branch of an unarchived Thread, and stops looking up the others.
    fn sync_lookups(&mut self, cx: &mut Context<Self>) {
        let mut wanted_branches = HashSet::<LookupKey>::default();
        let mut wanted_links = self.viewers.keys().cloned().collect::<HashSet<_>>();
        for (repository_id, tracked) in &self.repositories {
            if let Some(branch) = &tracked.checked_out {
                wanted_branches.insert(LookupKey {
                    repository_id: *repository_id,
                    branch: branch.clone(),
                });
            }
        }
        let mut wanted_link_keys = HashMap::<LookupKey, HashSet<PullRequestKey>>::default();
        for thread in self.threads.values() {
            if thread.metadata.archived {
                continue;
            }
            for folder in &thread.folders {
                match self.folder_lookup(&thread.metadata, folder, cx) {
                    FolderLookup::Branch(key) => {
                        if let Some(link) = &folder.link {
                            wanted_link_keys
                                .entry(key.clone())
                                .or_default()
                                .insert(link.key.clone());
                        }
                        wanted_branches.insert(key);
                    }
                    FolderLookup::Link(key) => {
                        wanted_links.insert(key);
                    }
                    FolderLookup::None => {}
                }
            }
        }

        let count_before = self.branch_lookups.len() + self.link_lookups.len();
        self.branch_lookups
            .retain(|key, _| wanted_branches.contains(key));
        self.link_lookups
            .retain(|key, _| wanted_links.contains(key));
        let mut changed = self.branch_lookups.len() + self.link_lookups.len() != count_before;

        for key in wanted_branches {
            let Some(branch) = self
                .repositories
                .get(&key.repository_id)
                .and_then(|tracked| tracked.repository.upgrade())
                .map(|repository| branch_state(repository.read(cx), &key.branch))
            else {
                continue;
            };
            match self.branch_lookups.get_mut(&key) {
                None => {
                    // The first state seen is recorded without counting as a push.
                    let pushed = branch.pushed_state();
                    self.branch_lookups.insert(
                        key.clone(),
                        BranchLookup {
                            branch,
                            target: None,
                            status: if self.enabled {
                                BranchPullRequest::Loading
                            } else {
                                BranchPullRequest::NotApplicable
                            },
                            links: HashMap::default(),
                            checked_links: HashSet::default(),
                            refresh: None,
                            refresh_is_push: false,
                            timer: None,
                            timer_interval: None,
                            timer_deadline: None,
                            timer_due: false,
                            pushed,
                            follow_ups: None,
                        },
                    );
                    changed = true;
                    self.start_refresh(key, RefreshReason::BranchChanged, cx);
                }
                Some(lookup) if lookup.branch != branch => {
                    let mut pushed = false;
                    match (lookup.pushed.clone(), branch.pushed_state()) {
                        (_, None) => {}
                        (None, Some(state)) => lookup.pushed = Some(state),
                        (Some(previous), Some(Some(state))) => {
                            pushed = previous.as_ref() != Some(&state);
                            lookup.pushed = Some(Some(state));
                        }
                        // Commits not pushed yet keep the last pushed state.
                        (Some(_), Some(None)) => {}
                    }
                    lookup.branch = branch;
                    if pushed && self.enabled {
                        self.push_detected(key, cx);
                    } else {
                        self.start_refresh(key, RefreshReason::BranchChanged, cx);
                    }
                }
                Some(lookup) => {
                    let has_unread_link = wanted_link_keys.get(&key).is_some_and(|links| {
                        links
                            .iter()
                            .any(|link| !lookup.checked_links.contains(link))
                    });
                    if has_unread_link {
                        self.start_refresh(key, RefreshReason::Requested, cx);
                    }
                }
            }
        }

        for key in wanted_links {
            if !self.link_lookups.contains_key(&key) {
                self.link_lookups.insert(key.clone(), LinkLookup::default());
                changed = true;
                self.start_link_refresh(key, RefreshReason::BranchChanged, cx);
            }
        }

        let linked = self.link_open_pull_requests(cx);
        if !linked.is_empty() {
            changed = true;
            self.send_links_to_host(linked, cx);
        }
        self.reschedule_timers(cx);
        if changed {
            cx.notify();
        }
    }

    /// Links the open pull request a search already found to the Thread
    /// folders on its branch that have no link, such as a new Thread's.
    /// Gives the folders it linked.
    fn link_open_pull_requests(&mut self, cx: &App) -> Vec<(ThreadId, PathBuf)> {
        let mut new_links = Vec::new();
        for (thread_id, thread) in &self.threads {
            if thread.metadata.archived {
                continue;
            }
            for (index, folder) in thread.folders.iter().enumerate() {
                if folder.link.is_some() {
                    continue;
                }
                if let FolderLookup::Branch(key) = self.folder_lookup(&thread.metadata, folder, cx)
                    && let Some(pull_request) = self
                        .branch_lookups
                        .get(&key)
                        .and_then(|lookup| lookup.status.pull_request())
                        .filter(|pull_request| {
                            pull_request.state.is_open()
                                && !folder.unlinked.contains(&pull_request.key)
                        })
                {
                    new_links.push((*thread_id, index, key, pull_request.clone()));
                }
            }
        }

        let mut linked = Vec::new();
        for (thread_id, index, key, pull_request) in new_links {
            let Some(folder) = self
                .threads
                .get_mut(&thread_id)
                .and_then(|thread| thread.folders.get_mut(index))
            else {
                continue;
            };
            folder.link = Some(Link {
                key: pull_request.key.clone(),
                source: LinkSource::Discovered,
            });
            self.db_writes
                .unbounded_send(DatabaseWrite::SaveFolder(thread_id, folder.clone()))
                .log_err();
            linked.push((thread_id, folder.path.clone()));
            if let Some(lookup) = self.branch_lookups.get_mut(&key) {
                lookup.checked_links.insert(pull_request.key.clone());
                lookup.links.insert(pull_request.key.clone(), pull_request);
            }
        }
        linked
    }

    /// Where a Thread folder's pull request comes from: the lookup of its
    /// Thread Branch in the repository open for that folder, else its link alone.
    fn folder_lookup(
        &self,
        metadata: &ThreadMetadata,
        folder: &ThreadFolder,
        cx: &App,
    ) -> FolderLookup {
        if let Some(repository_id) = self.repository_for_folder(metadata, &folder.path, cx)
            && let Some(branch) = &folder.thread_branch
        {
            return FolderLookup::Branch(LookupKey {
                repository_id,
                branch: branch.clone(),
            });
        }
        match &folder.link {
            Some(link) => FolderLookup::Link(link.key.clone()),
            None => FolderLookup::None,
        }
    }

    /// The open repository that contains a Thread folder, in a project on the
    /// same machine as the Thread.
    fn repository_for_folder(
        &self,
        metadata: &ThreadMetadata,
        folder: &Path,
        cx: &App,
    ) -> Option<EntityId> {
        self.repositories
            .iter()
            .filter(|(_, tracked)| folder.starts_with(&tracked.work_directory))
            .filter(|(_, tracked)| {
                self.git_stores
                    .get(&tracked.git_store_id)
                    .and_then(|git_store| git_store.project.upgrade())
                    .is_some_and(|project| {
                        metadata.matches_remote_connection(
                            project.read(cx).remote_connection_options(cx),
                        )
                    })
            })
            .max_by_key(|(id, tracked)| {
                (
                    tracked.work_directory.components().count(),
                    std::cmp::Reverse(id.as_u64()),
                )
            })
            .map(|(id, _)| *id)
    }

    /// The repository roots of a Thread's folders, in folder order, each
    /// once. A folder whose repository isn't open keeps the entry that
    /// contains it, else is its own root.
    fn folder_roots(
        &self,
        metadata: &ThreadMetadata,
        folders: Vec<PathBuf>,
        entries: &[ThreadFolder],
        cx: &App,
    ) -> Vec<PathBuf> {
        let mut roots = Vec::with_capacity(folders.len());
        for folder in folders {
            let root = self
                .repository_for_folder(metadata, &folder, cx)
                .and_then(|repository_id| self.repositories.get(&repository_id))
                .map(|tracked| tracked.work_directory.to_path_buf())
                .or_else(|| {
                    entries
                        .iter()
                        .filter(|entry| folder.starts_with(&entry.path))
                        .max_by_key(|entry| entry.path.components().count())
                        .map(|entry| entry.path.clone())
                })
                .unwrap_or(folder);
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
        roots
    }

    fn checked_out_branch(
        &self,
        metadata: &ThreadMetadata,
        folder: &Path,
        cx: &App,
    ) -> Option<SharedString> {
        let repository_id = self.repository_for_folder(metadata, folder, cx)?;
        let repository = self
            .repositories
            .get(&repository_id)?
            .repository
            .upgrade()?;
        let branch = repository.read(cx).branch.as_ref()?;
        Some(SharedString::from(branch.name().to_string()))
    }

    /// Follows the Thread metadata store: gives new Threads their Thread
    /// Branches, updates them when a Thread sends a message, and forgets
    /// deleted Threads.
    fn sync_threads(&mut self, cx: &mut Context<Self>) {
        let Some(thread_metadata) = ThreadMetadataStore::try_global(cx) else {
            return;
        };
        let thread_metadata = thread_metadata.read(cx);
        if !thread_metadata.is_loaded() {
            return;
        }

        let mut writes = Vec::new();
        let mut changed = false;
        match std::mem::replace(&mut self.database_rows, DatabaseRows::Merged) {
            DatabaseRows::Loading => {
                self.database_rows = DatabaseRows::Loading;
                return;
            }
            DatabaseRows::Loaded(mut rows) => {
                for metadata in thread_metadata.entries() {
                    self.seen_thread_ids.insert(metadata.thread_id);
                    if let Some(folders) = rows.remove(&metadata.thread_id) {
                        self.threads.insert(
                            metadata.thread_id,
                            TrackedThread {
                                metadata: metadata.clone(),
                                folders,
                            },
                        );
                    }
                }
                writes.extend(rows.into_keys().map(DatabaseWrite::DeleteThread));
                changed = true;
            }
            DatabaseRows::Merged => {}
        }

        self.threads.retain(|thread_id, _| {
            let present = thread_metadata.entry(*thread_id).is_some();
            if !present {
                writes.push(DatabaseWrite::DeleteThread(*thread_id));
                changed = true;
            }
            present
        });

        // Metadata changes often, such as on every streamed update, so only
        // new and changed Threads are looked at.
        let changed_entries = thread_metadata
            .entries()
            .filter(|metadata| match self.threads.get(&metadata.thread_id) {
                Some(thread) => thread.metadata != **metadata,
                None => !self.seen_thread_ids.contains(&metadata.thread_id),
            })
            .cloned()
            .collect::<Vec<_>>();

        let mut sent_messages = Vec::new();
        let mut linked_host_threads = Vec::new();
        for metadata in changed_entries {
            changed = true;
            let thread_id = metadata.thread_id;
            // A Host reads its Threads' Thread Branches itself.
            if let Some((_, newly_linked)) = self.link_host_thread(&metadata, cx) {
                if newly_linked {
                    linked_host_threads.push(thread_id);
                }
                self.seen_thread_ids.insert(thread_id);
                match self.threads.get_mut(&thread_id) {
                    Some(thread) => {
                        if metadata.interacted_at.is_some()
                            && metadata.interacted_at != thread.metadata.interacted_at
                        {
                            sent_messages.push(thread_id);
                        }
                        thread.metadata = metadata;
                    }
                    None => {
                        self.threads.insert(
                            thread_id,
                            TrackedThread {
                                metadata,
                                folders: Vec::new(),
                            },
                        );
                    }
                }
                continue;
            }
            let folder_paths = metadata
                .folder_paths()
                .ordered_paths()
                .cloned()
                .collect::<Vec<_>>();

            let Some(thread) = self.threads.get(&thread_id) else {
                self.seen_thread_ids.insert(thread_id);
                let folders = self
                    .folder_roots(&metadata, folder_paths, &[], cx)
                    .into_iter()
                    .map(|path| ThreadFolder {
                        thread_branch: self.checked_out_branch(&metadata, &path, cx),
                        path,
                        link: None,
                        unlinked: Vec::new(),
                    })
                    .collect::<Vec<_>>();
                writes.extend(
                    folders
                        .iter()
                        .map(|folder| DatabaseWrite::SaveFolder(thread_id, folder.clone())),
                );
                self.threads
                    .insert(thread_id, TrackedThread { metadata, folders });
                continue;
            };

            let sent_message = metadata.interacted_at.is_some()
                && metadata.interacted_at != thread.metadata.interacted_at;
            if sent_message {
                sent_messages.push(thread_id);
            }
            let roots = self.folder_roots(&metadata, folder_paths, &thread.folders, cx);
            let folders_changed = thread.folders.len() != roots.len()
                || thread
                    .folders
                    .iter()
                    .zip(&roots)
                    .any(|(folder, root)| folder.path != *root);
            if !sent_message && !folders_changed {
                if let Some(thread) = self.threads.get_mut(&thread_id) {
                    thread.metadata = metadata;
                }
                continue;
            }

            let checked_out = roots
                .iter()
                .cloned()
                .map(|path| {
                    let branch = self.checked_out_branch(&metadata, &path, cx);
                    (path, branch)
                })
                .collect::<Vec<_>>();
            let Some(thread) = self.threads.get_mut(&thread_id) else {
                continue;
            };
            let mut folders = Vec::with_capacity(checked_out.len());
            for (path, branch) in checked_out {
                // An entry inside the root, made before its repository was
                // open, moves to the root with its link.
                let position = thread
                    .folders
                    .iter()
                    .position(|folder| folder.path == path)
                    .or_else(|| {
                        thread.folders.iter().position(|folder| {
                            folder.path.starts_with(&path) && !roots.contains(&folder.path)
                        })
                    });
                let mut folder = match position {
                    Some(position) => {
                        let mut folder = thread.folders.remove(position);
                        if folder.path != path {
                            writes
                                .push(DatabaseWrite::DeleteFolder(thread_id, folder.path.clone()));
                            folder.path = path;
                            writes.push(DatabaseWrite::SaveFolder(thread_id, folder.clone()));
                            if !folder.unlinked.is_empty() {
                                writes.push(DatabaseWrite::SaveUnlinked(
                                    thread_id,
                                    folder.path.clone(),
                                    folder.unlinked.clone(),
                                ));
                            }
                        }
                        folder
                    }
                    None => {
                        let folder = ThreadFolder {
                            path,
                            thread_branch: branch.clone(),
                            link: None,
                            unlinked: Vec::new(),
                        };
                        writes.push(DatabaseWrite::SaveFolder(thread_id, folder.clone()));
                        folder
                    }
                };
                if sent_message
                    && let Some(branch) = branch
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
                    writes.push(DatabaseWrite::SaveFolder(thread_id, folder.clone()));
                }
                folders.push(folder);
            }
            writes.extend(
                thread
                    .folders
                    .drain(..)
                    .map(|folder| DatabaseWrite::DeleteFolder(thread_id, folder.path)),
            );
            thread.folders = folders;
            thread.metadata = metadata;
        }

        for write in writes {
            self.db_writes.unbounded_send(write).log_err();
        }
        for thread_id in sent_messages {
            self.developer_sent_message(thread_id);
        }
        for thread_id in linked_host_threads {
            self.host_thread_linked(thread_id, cx);
        }
        if changed {
            self.sync_lookups(cx);
            cx.notify();
        }
        self.sync_watches(cx);
    }

    /// The links of the unarchived Thread folders looked up by `key`, each
    /// with whether every folder linking it set it by hand.
    fn links_for(&self, key: &LookupKey, cx: &App) -> HashMap<PullRequestKey, bool> {
        let mut links = HashMap::<PullRequestKey, bool>::default();
        for thread in self.threads.values() {
            if thread.metadata.archived {
                continue;
            }
            for folder in &thread.folders {
                if let Some(link) = &folder.link
                    && self.folder_lookup(&thread.metadata, folder, cx)
                        == FolderLookup::Branch(key.clone())
                {
                    let set_by_hand = link.source == LinkSource::SetByHand;
                    links
                        .entry(link.key.clone())
                        .and_modify(|all_by_hand| *all_by_hand &= set_by_hand)
                        .or_insert(set_by_hand);
                }
            }
        }
        links
    }

    fn start_refresh(&mut self, key: LookupKey, reason: RefreshReason, cx: &mut Context<Self>) {
        let Some(lookup) = self.branch_lookups.get_mut(&key) else {
            return;
        };
        if reason == RefreshReason::Requested && lookup.refresh.is_some() {
            return;
        }
        // Taken now, so lookups started together read and search together.
        let read_ticket = self.client.read_ticket();
        let search_ticket = self.client.search_ticket();
        lookup.refresh_is_push = reason == RefreshReason::Pushed;
        lookup.refresh = Some(cx.spawn({
            let key = key.clone();
            async move |this, cx| {
                Self::refresh(
                    this.clone(),
                    key.clone(),
                    reason,
                    read_ticket,
                    search_ticket,
                    cx,
                )
                .await
                .log_err();
                this.update(cx, |this, cx| {
                    if let Some(lookup) = this.branch_lookups.get_mut(&key) {
                        lookup.refresh = None;
                        lookup.refresh_is_push = false;
                    }
                    // A refresh that found nothing new doesn't restart the
                    // timer, though what it is due for may have changed.
                    this.reschedule_branch_timer(&key, cx);
                })
                .ok();
            }
        }));
    }

    async fn refresh(
        this: WeakEntity<Self>,
        key: LookupKey,
        reason: RefreshReason,
        read_ticket: ReadTicket,
        search_ticket: SearchTicket,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        let Some(input) = this.read_with(cx, |this, cx| {
            let tracked = this.repositories.get(&key.repository_id)?;
            let lookup = this.branch_lookups.get(&key)?;
            let links = this.links_for(&key, cx);
            Some(RefreshInput {
                client: this.client.clone(),
                enabled: this.enabled,
                repository: tracked.repository.upgrade()?,
                branch: lookup.branch.clone(),
                remote_urls: tracked.remote_urls.clone(),
                previous_target: lookup.target.clone(),
                status: lookup.status.clone(),
                shows_finished_pull_request: lookup
                    .status
                    .pull_request()
                    .into_iter()
                    .chain(lookup.links.values())
                    .any(|pull_request| !pull_request.state.is_open()),
                all_links_read: links.keys().all(|link| lookup.checked_links.contains(link)),
                links,
            })
        })?
        else {
            return Ok(());
        };
        let RefreshInput {
            client,
            enabled,
            repository,
            branch,
            remote_urls,
            previous_target,
            status,
            shows_finished_pull_request,
            all_links_read,
            links,
        } = input;

        if !enabled {
            return Self::finish(
                &this,
                key,
                None,
                BranchPullRequest::NotApplicable,
                HashMap::default(),
                cx,
            );
        }

        let remote_urls = match remote_urls.filter(|urls| {
            urls.read_with == (branch.origin_url.clone(), branch.upstream_url.clone())
        }) {
            Some(remote_urls) => remote_urls,
            None => {
                let remote_urls = read_remote_urls(&repository, &branch, cx).await;
                this.update(cx, |this, _| {
                    if let Some(tracked) = this.repositories.get_mut(&key.repository_id) {
                        tracked.remote_urls = Some(remote_urls.clone());
                    }
                })?;
                remote_urls
            }
        };

        let target = match resolve_target(&repository, &branch, &remote_urls.by_name, cx).await {
            Resolution::NotApplicable => None,
            Resolution::Target(target) => Some(target),
        };

        if reason == RefreshReason::BranchChanged
            && all_links_read
            && let Some(previous_target) = &previous_target
            && let Some(target) = &target
            && previous_target.repository == target.repository
            && previous_target.head == target.head
        {
            // A new commit doesn't change an open pull request or create one,
            // but it may be new work after a merged or closed one.
            if previous_target.tip == target.tip || !shows_finished_pull_request {
                let target = target.clone();
                this.update(cx, |this, _| {
                    if let Some(lookup) = this.branch_lookups.get_mut(&key) {
                        lookup.target = Some(target);
                    }
                })?;
                return Ok(());
            }
        }

        let read_links = links.keys().cloned().collect::<HashSet<_>>();
        let link_checks = check_links(&client, read_ticket, links, branch.tip.as_ref(), cx).await;
        this.update(cx, |this, _| {
            if let Some(lookup) = this.branch_lookups.get_mut(&key) {
                lookup.checked_links.extend(read_links);
            }
        })?;

        let Some(target) = target else {
            return Self::finish(
                &this,
                key,
                None,
                BranchPullRequest::NotApplicable,
                link_checks,
                cx,
            );
        };

        let Some(token) = client.token(&target.repository.host, cx).await else {
            let host = target.repository.host.clone();
            return Self::finish(
                &this,
                key,
                Some(target),
                BranchPullRequest::MissingToken { host },
                link_checks,
                cx,
            );
        };

        let status = match find_branch_pull_request(&client, search_ticket, &target, &token).await {
            Ok(Some(pull_request)) => BranchPullRequest::PullRequest(pull_request),
            Ok(None) => BranchPullRequest::NoPullRequest,
            Err(error) => {
                log::error!(
                    "failed to look up the pull request for {}/{}:{}: {error:#}",
                    target.repository.owner,
                    target.repository.name,
                    target.head
                );
                match status {
                    BranchPullRequest::PullRequest(_) | BranchPullRequest::NoPullRequest => status,
                    _ => BranchPullRequest::NoPullRequest,
                }
            }
        };
        Self::finish(&this, key, Some(target), status, link_checks, cx)
    }

    /// Stores a branch's lookup, applies the link rules to the Thread
    /// folders on that branch, and schedules the next poll.
    fn finish(
        this: &WeakEntity<Self>,
        key: LookupKey,
        target: Option<LookupTarget>,
        status: BranchPullRequest,
        link_checks: HashMap<PullRequestKey, LinkCheck>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        this.update(cx, |this, cx| {
            if !this.branch_lookups.contains_key(&key) {
                return;
            }
            let folders_on_branch = this
                .threads
                .iter()
                .filter(|(_, thread)| !thread.metadata.archived)
                .flat_map(|(thread_id, thread)| {
                    thread
                        .folders
                        .iter()
                        .enumerate()
                        .filter(|(_, folder)| {
                            this.folder_lookup(&thread.metadata, folder, cx)
                                == FolderLookup::Branch(key.clone())
                        })
                        .map(|(index, _)| (*thread_id, index))
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>();

            let previous_links = this
                .branch_lookups
                .get(&key)
                .map(|lookup| lookup.links.clone())
                .unwrap_or_default();
            let discovered = status
                .pull_request()
                .filter(|pull_request| pull_request.state.is_open())
                .cloned();
            let mut links = HashMap::<PullRequestKey, PullRequest>::default();
            let mut writes = Vec::new();
            let mut relinked = Vec::new();
            for (thread_id, index) in folders_on_branch {
                let Some(folder) = this
                    .threads
                    .get_mut(&thread_id)
                    .and_then(|thread| thread.folders.get_mut(index))
                else {
                    continue;
                };
                let mut changed = false;
                if let Some(link) = &folder.link {
                    let set_by_hand = link.source == LinkSource::SetByHand;
                    let keep = match link_checks.get(&link.key) {
                        Some(LinkCheck::Found {
                            pull_request,
                            tip_contained,
                        }) => {
                            let keep = pull_request.state.is_open()
                                || set_by_hand
                                || *tip_contained != Some(false);
                            if keep {
                                links.insert(link.key.clone(), pull_request.clone());
                            }
                            keep
                        }
                        Some(LinkCheck::Missing) => set_by_hand,
                        None => {
                            if let Some(pull_request) = previous_links.get(&link.key) {
                                links.insert(link.key.clone(), pull_request.clone());
                            }
                            true
                        }
                    };
                    if !keep {
                        folder.link = None;
                        changed = true;
                    }
                }
                if folder.link.is_none()
                    && let Some(pull_request) = &discovered
                    && !folder.unlinked.contains(&pull_request.key)
                {
                    folder.link = Some(Link {
                        key: pull_request.key.clone(),
                        source: LinkSource::Discovered,
                    });
                    links.insert(pull_request.key.clone(), pull_request.clone());
                    changed = true;
                }
                if changed {
                    writes.push(DatabaseWrite::SaveFolder(thread_id, folder.clone()));
                    relinked.push((thread_id, folder.path.clone()));
                }
            }

            let Some(lookup) = this.branch_lookups.get_mut(&key) else {
                return;
            };
            let is_open = status
                .pull_request()
                .into_iter()
                .chain(links.values())
                .any(|pull_request| pull_request.state.is_open());
            if is_open {
                lookup.follow_ups = None;
            }
            lookup.target = target;
            lookup.checked_links.extend(links.keys().cloned());
            let mut changed =
                lookup.status != status || lookup.links != links || !writes.is_empty();
            // A view's copy should never be older than the branch's.
            for pull_request in status.pull_request().into_iter().chain(links.values()) {
                if let Some(link_lookup) = this.link_lookups.get_mut(&pull_request.key)
                    && link_lookup.pull_request.as_ref() != Some(pull_request)
                {
                    link_lookup.pull_request = Some(pull_request.clone());
                    changed = true;
                }
            }
            lookup.status = status;
            lookup.links = links;
            for write in writes {
                this.db_writes.unbounded_send(write).log_err();
            }
            this.send_links_to_host(relinked, cx);
            let interval = this.timer_interval(&key, cx);
            this.start_branch_timer(key, interval, cx);
            if changed {
                cx.notify();
            }
        })
    }

    /// How long until the branch is looked up again, without a trigger.
    fn timer_interval(&self, key: &LookupKey, cx: &App) -> Option<Duration> {
        let lookup = self.branch_lookups.get(key)?;
        let is_open = lookup
            .status
            .pull_request()
            .into_iter()
            .chain(lookup.links.values())
            .any(|pull_request| pull_request.state.is_open());
        if is_open {
            return Some(if self.polls_open_pull_request_often(key, cx) {
                OPEN_PULL_REQUEST_REFRESH_INTERVAL
            } else {
                IDLE_PULL_REQUEST_REFRESH_INTERVAL
            });
        }
        let on_github = lookup.target.is_some() && lookup.branch.upstream_ref.is_some();
        let no_open_pull_request = matches!(
            lookup.status,
            BranchPullRequest::NoPullRequest | BranchPullRequest::PullRequest(_)
        );
        (on_github
            && no_open_pull_request
            && self.has_recent_thread(
                &FolderLookup::Branch(key.clone()),
                RECENT_THREAD_ACTIVITY,
                cx,
            ))
        .then_some(RECENT_BRANCH_REFRESH_INTERVAL)
    }

    /// Whether the branch's open pull requests are read every 2 minutes:
    /// while the branch is checked out with an open pull request, one of
    /// them is watched, or a Thread on the branch was active lately.
    fn polls_open_pull_request_often(&self, key: &LookupKey, cx: &App) -> bool {
        let Some(lookup) = self.branch_lookups.get(key) else {
            return false;
        };
        let checked_out = self
            .repositories
            .get(&key.repository_id)
            .is_some_and(|tracked| tracked.checked_out.as_ref() == Some(&key.branch));
        let shows_open_pull_request = lookup
            .status
            .pull_request()
            .is_some_and(|pull_request| pull_request.state.is_open());
        (checked_out && shows_open_pull_request)
            || lookup
                .status
                .pull_request()
                .into_iter()
                .chain(lookup.links.values())
                .any(|pull_request| self.watches_pull_request(&pull_request.key))
            || self.has_recent_thread(
                &FolderLookup::Branch(key.clone()),
                ACTIVE_THREAD_ACTIVITY,
                cx,
            )
    }

    /// How long until a pull request followed by number is read again,
    /// without a trigger.
    fn link_timer_interval(&self, key: &PullRequestKey, cx: &App) -> Option<Duration> {
        let lookup = self.link_lookups.get(key)?;
        let is_open = lookup
            .pull_request
            .as_ref()
            .is_some_and(|pull_request| pull_request.state.is_open());
        if !is_open {
            return None;
        }
        let often = self.viewers.contains_key(key)
            || self.watches_pull_request(key)
            || self.has_recent_thread(&FolderLookup::Link(key.clone()), ACTIVE_THREAD_ACTIVITY, cx);
        Some(if often {
            OPEN_PULL_REQUEST_REFRESH_INTERVAL
        } else {
            IDLE_PULL_REQUEST_REFRESH_INTERVAL
        })
    }

    fn start_branch_timer(
        &mut self,
        key: LookupKey,
        interval: Option<Duration>,
        cx: &mut Context<Self>,
    ) {
        let Some(lookup) = self.branch_lookups.get_mut(&key) else {
            return;
        };
        lookup.timer_due = false;
        lookup.timer_interval = interval;
        lookup.timer_deadline = interval.map(|interval| cx.background_executor().now() + interval);
        lookup.timer = interval.map(|interval| {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(interval).await;
                this.update(cx, |this, cx| this.timers_fired(cx)).ok();
            })
        });
    }

    fn start_link_timer(
        &mut self,
        key: PullRequestKey,
        interval: Option<Duration>,
        cx: &mut Context<Self>,
    ) {
        let Some(lookup) = self.link_lookups.get_mut(&key) else {
            return;
        };
        lookup.timer_due = false;
        lookup.timer_interval = interval;
        lookup.timer_deadline = interval.map(|interval| cx.background_executor().now() + interval);
        lookup.timer = interval.map(|interval| {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(interval).await;
                this.update(cx, |this, cx| this.timers_fired(cx)).ok();
            })
        });
    }

    /// Restarts the timers whose interval changed without a lookup, such as
    /// when a Thread becomes active again, a new Thread makes a branch due for
    /// one, or a pull request opens in a tab.
    fn reschedule_timers(&mut self, cx: &mut Context<Self>) {
        let branch_keys = self.branch_lookups.keys().cloned().collect::<Vec<_>>();
        for key in branch_keys {
            self.reschedule_branch_timer(&key, cx);
        }
        let link_keys = self.link_lookups.keys().cloned().collect::<Vec<_>>();
        for key in link_keys {
            self.reschedule_link_timer(&key, cx);
        }
    }

    fn reschedule_branch_timer(&mut self, key: &LookupKey, cx: &mut Context<Self>) {
        let Some(lookup) = self.branch_lookups.get(key) else {
            return;
        };
        if lookup.refresh.is_some() || lookup.timer_due {
            return;
        }
        let interval = self.timer_interval(key, cx);
        if self.branch_lookups.get(key).is_some_and(|lookup| {
            lookup.timer_interval != interval
                || (interval.is_some() && lookup.timer_deadline.is_none())
        }) {
            self.start_branch_timer(key.clone(), interval, cx);
        }
    }

    fn reschedule_link_timer(&mut self, key: &PullRequestKey, cx: &mut Context<Self>) {
        let Some(lookup) = self.link_lookups.get(key) else {
            return;
        };
        if lookup.refresh.is_some() || lookup.timer_due {
            return;
        }
        let interval = self.link_timer_interval(key, cx);
        if self.link_lookups.get(key).is_some_and(|lookup| {
            lookup.timer_interval != interval
                || (interval.is_some() && lookup.timer_deadline.is_none())
        }) {
            self.start_link_timer(key.clone(), interval, cx);
        }
    }

    fn start_link_refresh(
        &mut self,
        key: PullRequestKey,
        reason: RefreshReason,
        cx: &mut Context<Self>,
    ) {
        let Some(lookup) = self.link_lookups.get_mut(&key) else {
            return;
        };
        if reason == RefreshReason::Requested && lookup.refresh.is_some() {
            return;
        }
        // Taken now, so polls that are due together read together.
        let read_ticket = self.client.read_ticket();
        lookup.refresh = Some(cx.spawn({
            let key = key.clone();
            async move |this, cx| {
                let (client, enabled, viewed) = match this.read_with(cx, |this, _| {
                    (
                        this.client.clone(),
                        this.enabled,
                        this.viewers.contains_key(&key),
                    )
                }) {
                    Ok(result) => result,
                    Err(_) => return,
                };
                let pull_request = if enabled {
                    match check_links(
                        &client,
                        read_ticket,
                        [(key.clone(), true)].into_iter().collect(),
                        None,
                        cx,
                    )
                    .await
                    .remove(&key)
                    {
                        Some(LinkCheck::Found { pull_request, .. }) => Some(Some(pull_request)),
                        Some(LinkCheck::Missing) => Some(None),
                        None => None,
                    }
                } else {
                    Some(None)
                };
                let (discussion, checks) = match &pull_request {
                    Some(Some(_)) if viewed => (
                        read_discussion(&client, &key, cx).await,
                        read_checks(&client, &key, cx).await,
                    ),
                    _ => (None, None),
                };
                this.update(cx, |this, cx| {
                    let Some(lookup) = this.link_lookups.get_mut(&key) else {
                        return;
                    };
                    lookup.refresh = None;
                    let read = pull_request.is_some();
                    if let Some(pull_request) = pull_request {
                        if pull_request.is_none() && lookup.discussion.take().is_some() {
                            cx.notify();
                        }
                        if pull_request.is_none() && lookup.checks.take().is_some() {
                            cx.notify();
                        }
                        if lookup.pull_request != pull_request {
                            lookup.pull_request = pull_request;
                            cx.notify();
                        }
                    }
                    if let Some(discussion) = discussion
                        && lookup.discussion.as_ref() != Some(&discussion)
                    {
                        lookup.discussion = Some(discussion);
                        cx.notify();
                    }
                    if let Some(checks) = checks
                        && lookup.checks.as_ref() != Some(&checks)
                    {
                        lookup.checks = Some(checks);
                        cx.notify();
                    }
                    if read {
                        let interval = this.link_timer_interval(&key, cx);
                        this.start_link_timer(key, interval, cx);
                    }
                })
                .ok();
            }
        }));
    }
}

/// Reads a pull request's Review Conversations and PR Comments. `None` when
/// there is no token or reading failed.
async fn read_discussion(
    client: &Client,
    key: &PullRequestKey,
    cx: &AsyncApp,
) -> Option<PullRequestDiscussion> {
    let token = client.token(&key.repository.host, cx).await?;
    client
        .discussion(key, &token)
        .await
        .with_context(|| {
            format!(
                "failed to read the Review Conversations of {}/{}#{}",
                key.repository.owner, key.repository.name, key.number
            )
        })
        .log_err()
}

/// Reads a pull request's checks with the log tails of failed GitHub Actions
/// jobs. `None` when there is no token or reading failed.
async fn read_checks(
    client: &Client,
    key: &PullRequestKey,
    cx: &AsyncApp,
) -> Option<PullRequestChecks> {
    let token = client.token(&key.repository.host, cx).await?;
    client
        .checks(key, &token)
        .await
        .with_context(|| {
            format!(
                "failed to read the checks of {}/{}#{}",
                key.repository.owner, key.repository.name, key.number
            )
        })
        .log_err()
        .flatten()
}

/// Reads each linked pull request by number, together with other lookups'
/// reads. For a merged or closed one that some folder didn't set by hand,
/// also checks whether `tip` is part of it. Links that couldn't be read are
/// left out.
async fn check_links(
    client: &Client,
    ticket: ReadTicket,
    links: HashMap<PullRequestKey, bool>,
    tip: Option<&SharedString>,
    cx: &AsyncApp,
) -> HashMap<PullRequestKey, LinkCheck> {
    let mut reads = Vec::new();
    for key in links.keys() {
        if let Some(token) = client.token(&key.repository.host, cx).await {
            reads.push((key.clone(), token));
        }
    }
    let tokens = reads
        .iter()
        .map(|(key, token)| (key.clone(), token.clone()))
        .collect::<HashMap<_, _>>();
    let mut checks = HashMap::default();
    for (key, result) in ticket.read(reads).await {
        let pull_request = match result {
            Ok(Some(pull_request)) => pull_request,
            Ok(None) => {
                checks.insert(key, LinkCheck::Missing);
                continue;
            }
            Err(error) => {
                log::error!(
                    "failed to read {}/{}#{}: {error:#}",
                    key.repository.owner,
                    key.repository.name,
                    key.number
                );
                continue;
            }
        };
        let all_set_by_hand = links.get(&key).copied().unwrap_or(true);
        let tip_contained = match (tip, tokens.get(&key)) {
            (Some(tip), Some(token)) if !pull_request.state.is_open() && !all_set_by_hand => client
                .tip_is_in_pull_request(&pull_request, tip, token)
                .await
                .log_err(),
            _ => None,
        };
        checks.insert(
            key,
            LinkCheck::Found {
                pull_request,
                tip_contained,
            },
        );
    }
    checks
}

/// The state of a branch, checked out or not.
fn branch_state(snapshot: &RepositorySnapshot, name: &SharedString) -> LocalBranch {
    if let Some(branch) = local_branch(snapshot)
        && branch.name == *name
    {
        return branch;
    }
    let entry = snapshot
        .branch_list
        .iter()
        .find(|branch| !branch.is_remote() && branch.name() == name.as_ref());
    LocalBranch {
        name: name.clone(),
        upstream_ref: entry
            .and_then(|branch| branch.upstream.as_ref())
            .map(|upstream| upstream.ref_name.clone()),
        ahead: entry
            .and_then(|branch| branch.upstream.as_ref())
            .and_then(|upstream| upstream.tracking.status())
            .map(|status| status.ahead),
        tip: entry
            .and_then(|branch| branch.most_recent_commit.as_ref())
            .map(|commit| commit.sha.clone()),
        remote_default_branch: snapshot.remote_default_branch.clone(),
        origin_url: snapshot.remote_origin_url.clone(),
        upstream_url: snapshot.remote_upstream_url.clone(),
    }
}

/// The checked-out branch. Its upstream comes from its entry in the branch
/// list, else from the checked-out branch summary, which is all older remote
/// servers send.
fn local_branch(snapshot: &RepositorySnapshot) -> Option<LocalBranch> {
    let checked_out = snapshot.branch.as_ref()?;
    let branch = snapshot
        .branch_list
        .iter()
        .find(|branch| !branch.is_remote() && branch.name() == checked_out.name())
        .unwrap_or(checked_out);
    Some(LocalBranch {
        name: SharedString::from(checked_out.name().to_string()),
        upstream_ref: branch
            .upstream
            .as_ref()
            .map(|upstream| upstream.ref_name.clone()),
        ahead: branch
            .upstream
            .as_ref()
            .and_then(|upstream| upstream.tracking.status())
            .map(|status| status.ahead),
        tip: snapshot
            .head_commit
            .as_ref()
            .map(|commit| commit.sha.clone()),
        remote_default_branch: snapshot.remote_default_branch.clone(),
        origin_url: snapshot.remote_origin_url.clone(),
        upstream_url: snapshot.remote_upstream_url.clone(),
    })
}

/// Whether the checked-out branch has no upstream to push to yet.
fn branch_needs_push(snapshot: &RepositorySnapshot) -> bool {
    snapshot.branch.as_ref().is_some_and(|branch| {
        branch
            .upstream
            .as_ref()
            .is_none_or(|upstream| matches!(upstream.tracking, UpstreamTracking::Gone))
    })
}

const TEMPLATE_FILE_NAME: &str = "pull_request_template.md";

/// Reads the first `pull_request_template.md` in `.github/`, the root, then
/// `docs/`, matching names case-insensitively, as GitHub does. Folders of
/// several templates are ignored, since GitHub only offers them by URL.
async fn load_template(
    project: &Entity<Project>,
    work_directory: &Path,
    cx: &mut AsyncApp,
) -> Option<String> {
    let open = project.update(cx, |project, cx| {
        let (worktree, root) = project.find_worktree(work_directory, cx)?;
        let snapshot = worktree.read(cx).snapshot();
        let named = |parent: &RelPath, name: &str, directory: bool| {
            snapshot
                .child_entries(parent)
                .find(|entry| {
                    entry.is_dir() == directory
                        && entry
                            .path
                            .file_name()
                            .is_some_and(|file_name| file_name.eq_ignore_ascii_case(name))
                })
                .map(|entry| entry.path.clone())
        };
        let path = [Some(".github"), None, Some("docs")]
            .into_iter()
            .find_map(|directory| {
                let directory = match directory {
                    Some(name) => named(&root, name, true)?,
                    None => root.clone(),
                };
                named(&directory, TEMPLATE_FILE_NAME, false)
            })?;
        let worktree_id = snapshot.id();
        Some(project.open_buffer(ProjectPath { worktree_id, path }, cx))
    })?;
    let buffer = open.await.log_err()?;
    Some(buffer.read_with(cx, |buffer, _| buffer.text()))
}

async fn read_remote_urls(
    repository: &Entity<Repository>,
    branch: &LocalBranch,
    cx: &mut AsyncApp,
) -> RemoteUrls {
    let read = repository.update(cx, |repository, _| repository.remote_urls());
    let mut by_name = match read.await {
        Ok(Ok(urls)) => urls.into_iter().collect::<HashMap<_, _>>(),
        Ok(Err(error)) => {
            log::warn!("failed to read remote URLs: {error:#}");
            HashMap::default()
        }
        Err(_) => HashMap::default(),
    };
    // Older remote servers return no URLs, so fall back to the synced ones.
    if by_name.is_empty() {
        by_name.extend(
            [
                ("origin", branch.origin_url.clone()),
                ("upstream", branch.upstream_url.clone()),
            ]
            .into_iter()
            .filter_map(|(name, url)| Some((name.to_string(), url?))),
        );
    }
    RemoteUrls {
        read_with: (branch.origin_url.clone(), branch.upstream_url.clone()),
        by_name,
    }
}

/// Finds the push remote's GitHub repository and the name the branch has there.
async fn resolve_target(
    repository: &Entity<Repository>,
    branch: &LocalBranch,
    remote_urls: &HashMap<String, String>,
    cx: &mut AsyncApp,
) -> Resolution {
    let Some((remote_name, head)) = push_destination(repository, branch, remote_urls, cx).await
    else {
        return Resolution::NotApplicable;
    };

    let default_branch = branch.remote_default_branch.as_ref().map(|default_branch| {
        split_remote_ref(
            &format!("refs/remotes/{default_branch}"),
            remote_urls.keys().map(String::as_str),
        )
        .map_or(default_branch.to_string(), |(_, name)| name.to_string())
    });
    if default_branch
        .as_deref()
        .is_some_and(|default_branch| head == default_branch || branch.name == default_branch)
    {
        return Resolution::NotApplicable;
    }

    let Some(url) = remote_urls.get(&remote_name) else {
        return Resolution::NotApplicable;
    };
    let registry = cx.update(|cx| GitHostingProviderRegistry::try_global(cx));
    match github_repository(url, registry) {
        Some(repository) => Resolution::Target(LookupTarget {
            repository,
            head,
            tip: branch.tip.clone(),
        }),
        None => Resolution::NotApplicable,
    }
}

/// The remote a branch pushes to and the branch's name there: its remote
/// upstream, else the push remote with the local name.
async fn push_destination(
    repository: &Entity<Repository>,
    branch: &LocalBranch,
    remote_urls: &HashMap<String, String>,
    cx: &mut AsyncApp,
) -> Option<(String, SharedString)> {
    let upstream = branch.upstream_ref.as_ref().and_then(|upstream_ref| {
        split_remote_ref(upstream_ref, remote_urls.keys().map(String::as_str))
    });
    match upstream {
        Some((remote_name, head)) => Some((
            remote_name.to_string(),
            SharedString::from(head.to_string()),
        )),
        None => {
            let remote_name = push_remote(repository, branch, remote_urls, cx).await?;
            Some((remote_name, branch.name.clone()))
        }
    }
}

/// The remote a branch without a remote upstream pushes to: the one git
/// reports for `<branch>@{push}`, else the only remote, else `origin`.
async fn push_remote(
    repository: &Entity<Repository>,
    branch: &LocalBranch,
    remote_urls: &HashMap<String, String>,
    cx: &mut AsyncApp,
) -> Option<String> {
    let remotes = repository.update(cx, |repository, _| {
        repository.get_remotes(Some(branch.name.to_string()), true)
    });
    let remotes = match remotes.await {
        Ok(Ok(remotes)) => remotes,
        Ok(Err(error)) => {
            log::warn!(
                "failed to read the push remote of {}: {error:#}",
                branch.name
            );
            Vec::new()
        }
        Err(_) => Vec::new(),
    };
    match remotes.as_slice() {
        [remote] => Some(remote.name.to_string()),
        _ => remote_urls
            .contains_key("origin")
            .then(|| "origin".to_string()),
    }
}

/// Splits `refs/remotes/<remote>/<branch>` into the remote and the branch.
/// Remote names can contain `/`, so the longest matching name wins.
fn split_remote_ref<'a, 'b>(
    ref_name: &'a str,
    remote_names: impl Iterator<Item = &'b str>,
) -> Option<(&'b str, &'a str)> {
    let rest = ref_name.strip_prefix("refs/remotes/")?;
    remote_names
        .filter_map(|remote_name| {
            let branch = rest.strip_prefix(remote_name)?.strip_prefix('/')?;
            (!branch.is_empty()).then_some((remote_name, branch))
        })
        .max_by_key(|(remote_name, _)| remote_name.len())
}

/// The GitHub repository a remote URL points to, if its host is github.com or
/// a host that `git_hosting_providers` recognizes as GitHub.
fn github_repository(
    url: &str,
    registry: Option<Arc<GitHostingProviderRegistry>>,
) -> Option<GitHubRepository> {
    if let Some(registry) = registry
        && let Some((provider, parsed)) = git::parse_git_remote_url(registry, url)
    {
        if !provider.is_github() {
            return None;
        }
        let host = provider.base_url().host_str()?.to_string();
        return Some(GitHubRepository::new(
            host,
            parsed.owner.to_string(),
            parsed.repo.to_string(),
        ));
    }

    let provider = Github::public_instance();
    let (provider, parsed) = match provider.parse_remote_url(url) {
        Some(parsed) => (provider, parsed),
        None => {
            let provider = Github::from_remote_url(url).ok()?;
            let parsed = provider.parse_remote_url(url)?;
            (provider, parsed)
        }
    };
    let host = provider.base_url().host_str()?.to_string();
    Some(GitHubRepository::new(
        host,
        parsed.owner.to_string(),
        parsed.repo.to_string(),
    ))
}

/// Applies the rules for a branch with no Linked Pull Request: an open pull
/// request from the push remote's owner, in its repository first and then in
/// the fork parent; otherwise the newest merged or closed one that contains
/// the branch tip.
async fn find_branch_pull_request(
    client: &Client,
    ticket: SearchTicket,
    target: &LookupTarget,
    token: &str,
) -> Result<Option<PullRequest>> {
    let search = ticket
        .search(&target.repository, &target.head, token)
        .await?;
    if search
        .default_branch
        .as_ref()
        .is_some_and(|default_branch| *default_branch == target.head)
    {
        return Ok(None);
    }

    let owner = &target.repository.owner;
    let candidates = search
        .own
        .into_iter()
        .chain(search.parent)
        .filter(|pull_request| {
            pull_request
                .head_repository
                .as_ref()
                .is_some_and(|head| head.owner.eq_ignore_ascii_case(owner))
        })
        .collect::<Vec<_>>();

    if let Some(open) = candidates
        .iter()
        .find(|pull_request| pull_request.state.is_open())
    {
        return Ok(Some(open.clone()));
    }

    let Some(tip) = &target.tip else {
        return Ok(None);
    };
    for pull_request in candidates {
        if client
            .tip_is_in_pull_request(&pull_request, tip, token)
            .await?
        {
            return Ok(Some(pull_request));
        }
    }
    Ok(None)
}

use util::ResultExt as _;
