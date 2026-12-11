use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::client::Client;
use crate::pull_request::{BranchPullRequest, GitHubRepository, PullRequest};
use crate::{GitHubDependencies, GitHubSettings};
use anyhow::Result;
use collections::{HashMap, HashSet};
use git::{GitHostingProvider as _, GitHostingProviderRegistry};
use git_hosting_providers::Github;
use gpui::{
    App, AppContext as _, AsyncApp, Context, Entity, EntityId, Global, SharedString, Subscription,
    Task, WeakEntity,
};
use project::Project;
use project::git_store::{
    GitStore, GitStoreEvent, Repository, RepositoryEvent, RepositorySnapshot,
};
use settings::{Settings as _, SettingsStore};

const FOCUS_REFRESH_INTERVAL: Duration = Duration::from_secs(60);
const OPEN_PULL_REQUEST_REFRESH_INTERVAL: Duration = Duration::from_secs(2 * 60);

struct GlobalPullRequestStore(Entity<PullRequestStore>);

impl Global for GlobalPullRequestStore {}

/// Finds the GitHub pull request of every repository's checked-out branch in
/// every open project, and keeps it fresh.
///
/// A branch's pull request lives in the repository of its push remote, or in
/// that repository's fork parent, and must come from the push remote's owner.
/// An open pull request always matches. A merged or closed one matches only
/// while the branch tip is part of it, so a reused branch name never shows an
/// old pull request. Nothing is looked up on the default branch or with no
/// branch checked out.
pub struct PullRequestStore {
    client: Arc<Client>,
    enabled: bool,
    git_stores: HashMap<EntityId, Vec<Subscription>>,
    repositories: HashMap<EntityId, TrackedRepository>,
    last_focus_refresh: Option<Instant>,
    _subscriptions: Vec<Subscription>,
}

struct TrackedRepository {
    repository: WeakEntity<Repository>,
    git_store_id: EntityId,
    branch: Option<LocalBranch>,
    remote_urls: Option<RemoteUrls>,
    target: Option<LookupTarget>,
    status: BranchPullRequest,
    refresh: Option<Task<()>>,
    poll: Option<Task<()>>,
}

/// The parts of a repository's state that decide which pull request it has.
#[derive(Clone, Debug, PartialEq)]
struct LocalBranch {
    name: SharedString,
    upstream_ref: Option<SharedString>,
    tip: Option<SharedString>,
    remote_default_branch: Option<SharedString>,
    origin_url: Option<String>,
    upstream_url: Option<String>,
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
    /// Focus, the periodic timer or a settings change. Skipped while a lookup runs.
    Requested,
    /// A push from Zed. Replaces a running lookup, which may predate the push.
    Pushed,
    /// A token was saved or deleted. Replaces a running lookup, which may use the old token.
    TokenChanged,
}

enum Resolution {
    NotApplicable,
    Target(LookupTarget),
}

impl PullRequestStore {
    pub fn global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalPullRequestStore>()
            .map(|global| global.0.clone())
    }

    /// Creates the store, makes it global, and starts tracking the
    /// repositories of every project created from now on.
    pub fn init_global(dependencies: GitHubDependencies, cx: &mut App) -> Entity<Self> {
        let store = cx.new(|cx| Self::new(dependencies, cx));
        cx.set_global(GlobalPullRequestStore(store.clone()));
        cx.observe_new::<Project>({
            let store = store.downgrade();
            move |project, _, cx| {
                let git_store = project.git_store().clone();
                store
                    .update(cx, |store, cx| store.track_git_store(git_store, cx))
                    .ok();
            }
        })
        .detach();
        store
    }

    fn new(dependencies: GitHubDependencies, cx: &mut Context<Self>) -> Self {
        let enabled = GitHubSettings::get_global(cx).github_integration;
        Self {
            client: Arc::new(Client::new(dependencies, cx.background_executor().clone())),
            enabled,
            git_stores: HashMap::default(),
            repositories: HashMap::default(),
            last_focus_refresh: None,
            _subscriptions: vec![cx.observe_global::<SettingsStore>(Self::settings_changed)],
        }
    }

    /// The pull request of the repository's checked-out branch.
    pub fn branch_pull_request(&self, repository: &Entity<Repository>) -> BranchPullRequest {
        self.repositories
            .get(&repository.entity_id())
            .map(|tracked| tracked.status.clone())
            .unwrap_or_default()
    }

    /// Call when a Zed window gains focus. Refreshes every repository's pull
    /// request and re-reads remote URLs, at most once a minute.
    pub fn window_activated(&mut self, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        if self
            .last_focus_refresh
            .is_some_and(|last| now.duration_since(last) < FOCUS_REFRESH_INTERVAL)
        {
            return;
        }
        self.last_focus_refresh = Some(now);
        let ids = self.repositories.keys().copied().collect::<Vec<_>>();
        for id in ids {
            if let Some(tracked) = self.repositories.get_mut(&id) {
                tracked.remote_urls = None;
            }
            self.start_refresh(id, RefreshReason::Requested, cx);
        }
    }

    /// Call after Zed pushed the repository's branch, so a pull request
    /// created for it shows up right away.
    pub fn repository_pushed(&mut self, repository: &Entity<Repository>, cx: &mut Context<Self>) {
        self.start_refresh(repository.entity_id(), RefreshReason::Pushed, cx);
    }

    /// The GitHub host of the repository's push remote, once the store has
    /// resolved it.
    pub fn github_host(&self, repository: &Entity<Repository>) -> Option<SharedString> {
        let target = self
            .repositories
            .get(&repository.entity_id())?
            .target
            .as_ref()?;
        Some(target.repository.host.clone())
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
        let ids = self
            .repositories
            .iter()
            .filter(|(_, tracked)| {
                tracked
                    .target
                    .as_ref()
                    .is_none_or(|target| target.repository.host == *host)
            })
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        for id in ids {
            self.start_refresh(id, RefreshReason::TokenChanged, cx);
        }
    }

    fn settings_changed(&mut self, cx: &mut Context<Self>) {
        let enabled = GitHubSettings::get_global(cx).github_integration;
        if enabled == self.enabled {
            return;
        }
        self.enabled = enabled;
        let ids = self.repositories.keys().copied().collect::<Vec<_>>();
        for id in ids {
            if let Some(tracked) = self.repositories.get_mut(&id) {
                tracked.target = None;
                tracked.refresh = None;
                tracked.poll = None;
            }
            self.start_refresh(id, RefreshReason::BranchChanged, cx);
        }
    }

    fn track_git_store(&mut self, git_store: Entity<GitStore>, cx: &mut Context<Self>) {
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
                cx.notify();
            }),
        ];
        self.git_stores.insert(git_store_id, subscriptions);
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
        let count_before = self.repositories.len();
        self.repositories
            .retain(|id, tracked| tracked.git_store_id != git_store_id || current_ids.contains(id));
        if self.repositories.len() != count_before {
            cx.notify();
        }

        for repository in repositories {
            let id = repository.entity_id();
            self.repositories
                .entry(id)
                .or_insert_with(|| TrackedRepository {
                    repository: repository.downgrade(),
                    git_store_id,
                    branch: None,
                    remote_urls: None,
                    target: None,
                    status: BranchPullRequest::NotApplicable,
                    refresh: None,
                    poll: None,
                });
            let branch = local_branch(&repository.read(cx).snapshot());
            self.branch_changed(id, branch, cx);
        }
    }

    fn branch_changed(
        &mut self,
        id: EntityId,
        branch: Option<LocalBranch>,
        cx: &mut Context<Self>,
    ) {
        let Some(tracked) = self.repositories.get_mut(&id) else {
            return;
        };
        if tracked.branch == branch {
            return;
        }
        let name_changed = tracked.branch.as_ref().map(|branch| &branch.name)
            != branch.as_ref().map(|branch| &branch.name);
        if name_changed {
            tracked.target = None;
            tracked.poll = None;
            tracked.status = if branch.is_some() && self.enabled {
                BranchPullRequest::Loading
            } else {
                BranchPullRequest::NotApplicable
            };
            cx.notify();
        }
        tracked.branch = branch;
        self.start_refresh(id, RefreshReason::BranchChanged, cx);
    }

    fn start_refresh(&mut self, id: EntityId, reason: RefreshReason, cx: &mut Context<Self>) {
        let Some(tracked) = self.repositories.get_mut(&id) else {
            return;
        };
        if reason == RefreshReason::Requested && tracked.refresh.is_some() {
            return;
        }
        tracked.refresh = Some(cx.spawn(async move |this, cx| {
            Self::refresh(this.clone(), id, reason, cx).await.log_err();
            this.update(cx, |this, _| {
                if let Some(tracked) = this.repositories.get_mut(&id) {
                    tracked.refresh = None;
                }
            })
            .ok();
        }));
    }

    async fn refresh(
        this: WeakEntity<Self>,
        id: EntityId,
        reason: RefreshReason,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        let Some((client, enabled, repository, branch, remote_urls, previous_target, status)) =
            this.read_with(cx, |this, _| {
                let tracked = this.repositories.get(&id)?;
                Some((
                    this.client.clone(),
                    this.enabled,
                    tracked.repository.upgrade()?,
                    tracked.branch.clone(),
                    tracked.remote_urls.clone(),
                    tracked.target.clone(),
                    tracked.status.clone(),
                ))
            })?
        else {
            return Ok(());
        };

        let Some(branch) = branch.filter(|_| enabled) else {
            return Self::finish(&this, id, None, BranchPullRequest::NotApplicable, cx);
        };

        let remote_urls = match remote_urls.filter(|urls| {
            urls.read_with == (branch.origin_url.clone(), branch.upstream_url.clone())
        }) {
            Some(remote_urls) => remote_urls,
            None => {
                let remote_urls = read_remote_urls(&repository, &branch, cx).await;
                this.update(cx, |this, _| {
                    if let Some(tracked) = this.repositories.get_mut(&id) {
                        tracked.remote_urls = Some(remote_urls.clone());
                    }
                })?;
                remote_urls
            }
        };

        let target = match resolve_target(&repository, &branch, &remote_urls.by_name, cx).await {
            Resolution::NotApplicable => {
                return Self::finish(&this, id, None, BranchPullRequest::NotApplicable, cx);
            }
            Resolution::Target(target) => target,
        };

        if reason == RefreshReason::BranchChanged
            && let Some(previous_target) = &previous_target
            && previous_target.repository == target.repository
            && previous_target.head == target.head
        {
            // A new commit doesn't change an open pull request or create one,
            // but it may be new work after a merged or closed one.
            let shows_finished_pull_request = status
                .pull_request()
                .is_some_and(|pull_request| !pull_request.state.is_open());
            if previous_target.tip == target.tip || !shows_finished_pull_request {
                this.update(cx, |this, _| {
                    if let Some(tracked) = this.repositories.get_mut(&id) {
                        tracked.target = Some(target);
                    }
                })?;
                return Ok(());
            }
        }

        let Some(token) = client.token(&target.repository.host, cx).await else {
            let host = target.repository.host.clone();
            return Self::finish(
                &this,
                id,
                Some(target),
                BranchPullRequest::MissingToken { host },
                cx,
            );
        };

        let status = match find_branch_pull_request(&client, &target, &token).await {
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
        Self::finish(&this, id, Some(target), status, cx)
    }

    fn finish(
        this: &WeakEntity<Self>,
        id: EntityId,
        target: Option<LookupTarget>,
        status: BranchPullRequest,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        this.update(cx, |this, cx| {
            let Some(tracked) = this.repositories.get_mut(&id) else {
                return;
            };
            let is_open = status
                .pull_request()
                .is_some_and(|pull_request| pull_request.state.is_open());
            tracked.poll = is_open.then(|| {
                cx.spawn(async move |this, cx| {
                    cx.background_executor()
                        .timer(OPEN_PULL_REQUEST_REFRESH_INTERVAL)
                        .await;
                    this.update(cx, |this, cx| {
                        this.start_refresh(id, RefreshReason::Requested, cx)
                    })
                    .ok();
                })
            });
            tracked.target = target;
            if tracked.status != status {
                tracked.status = status;
                cx.notify();
            }
        })
    }
}

fn local_branch(snapshot: &RepositorySnapshot) -> Option<LocalBranch> {
    let branch = snapshot.branch.as_ref()?;
    Some(LocalBranch {
        name: SharedString::from(branch.name().to_string()),
        upstream_ref: branch
            .upstream
            .as_ref()
            .map(|upstream| upstream.ref_name.clone()),
        tip: snapshot
            .head_commit
            .as_ref()
            .map(|commit| commit.sha.clone()),
        remote_default_branch: snapshot.remote_default_branch.clone(),
        origin_url: snapshot.remote_origin_url.clone(),
        upstream_url: snapshot.remote_upstream_url.clone(),
    })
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
    let upstream = branch.upstream_ref.as_ref().and_then(|upstream_ref| {
        split_remote_ref(upstream_ref, remote_urls.keys().map(String::as_str))
    });
    let (remote_name, head) = match upstream {
        Some((remote_name, head)) => (
            remote_name.to_string(),
            SharedString::from(head.to_string()),
        ),
        None => {
            let Some(remote_name) = push_remote(repository, branch, remote_urls, cx).await else {
                return Resolution::NotApplicable;
            };
            (remote_name, branch.name.clone())
        }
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
    target: &LookupTarget,
    token: &str,
) -> Result<Option<PullRequest>> {
    let search = client
        .search_branch(&target.repository, &target.head, token)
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
