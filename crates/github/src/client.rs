use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use collections::HashMap;
use futures::channel::oneshot;
use futures::{AsyncReadExt as _, FutureExt as _};
use git_hosting_providers::GitHostingProviderSettings;
use gpui::{App, AsyncApp, BackgroundExecutor, SharedString, Task};
use http_client::{
    AsyncBody, HttpRequestExt as _, Method, RedirectPolicy, Request, StatusCode, Url,
    http::HeaderMap,
};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::json;
use settings::{GitHostingProviderKind, Settings as _};
use util::ResultExt as _;

use crate::GitHubDependencies;
use crate::checks::{
    ActionsJob, CheckLog, ChecksData, LOG_DOWNLOAD_MAX_BYTES, PULL_REQUEST_CHECKS_QUERY,
    PullRequestChecks, log_tail, sort_checks,
};
use crate::pull_request::{
    ChecksStatus, Comment, CreatePullRequestError, GitHubRepository, Mergeability, NewPullRequest,
    PullRequest, PullRequestChoice, PullRequestDiscussion, PullRequestKey, PullRequestState,
    ReviewConversation, ReviewDecision,
};

const GH_TIMEOUT: Duration = Duration::from_secs(10);
const GH_TOKEN_CACHE_DURATION: Duration = Duration::from_secs(5 * 60);
const DEFAULT_RATE_LIMIT_WAIT: Duration = Duration::from_secs(60);
const MAX_RATE_LIMIT_WAIT: Duration = Duration::from_secs(60 * 60);
const MAX_BATCH_WAIT: Duration = Duration::from_secs(1);
const MAX_BATCH_SIZE: usize = 20;

const TOKEN_CREDENTIALS_USERNAME: &str = "token";

/// The keychain entry a token for `host` is saved under.
pub fn token_credentials_url(host: &str) -> String {
    format!("https://{host}/zed-github-token")
}

/// Reads a host typed by the user, such as `github.com` or
/// `https://GitHub.example.com/`, as the lowercase host name lookups use.
pub(crate) fn parse_host(input: &str) -> Result<SharedString> {
    let input = input.trim();
    let url = if input.contains("://") {
        Url::parse(input)
    } else {
        Url::parse(&format!("https://{input}"))
    };
    url.ok()
        .and_then(|url| {
            url.host_str()
                .map(|host| SharedString::from(host.to_lowercase()))
        })
        .filter(|host| !host.is_empty())
        .with_context(|| format!("\"{input}\" is not a host name, such as github.com"))
}

/// Hosts whose API is at `api.{host}`.
fn has_api_subdomain(host: &str) -> bool {
    host == "github.com" || host.ends_with(".ghe.com")
}

fn is_github_host_in_user_settings(host: &str, cx: &App) -> bool {
    GitHostingProviderSettings::get_global(cx)
        .git_hosting_providers
        .iter()
        .filter(|provider| matches!(provider.provider, GitHostingProviderKind::Github))
        .filter_map(|provider| Url::parse(&provider.base_url).ok())
        .any(|url| {
            url.host_str()
                .is_some_and(|provider_host| provider_host.eq_ignore_ascii_case(host))
        })
}

fn graphql_url(host: &str) -> String {
    if has_api_subdomain(host) {
        format!("https://api.{host}/graphql")
    } else {
        format!("https://{host}/api/graphql")
    }
}

fn rest_url(host: &str, path: &str) -> String {
    if has_api_subdomain(host) {
        format!("https://api.{host}/{path}")
    } else {
        format!("https://{host}/api/v3/{path}")
    }
}

/// Talks to GitHub's API with a token found on this computer. Shared by every
/// lookup, so rate limits and caches apply across repositories.
pub(crate) struct Client {
    dependencies: GitHubDependencies,
    executor: BackgroundExecutor,
    state: Mutex<ClientState>,
}

#[derive(Default)]
struct ClientState {
    rate_limited_until: HashMap<SharedString, Instant>,
    saved_tokens: HashMap<SharedString, Option<String>>,
    gh_tokens: HashMap<SharedString, (Instant, Option<String>)>,
    tip_in_pull_request: HashMap<(PullRequestKey, SharedString), bool>,
    /// The login of each token's user, by host and token.
    viewer_logins: HashMap<(SharedString, String), SharedString>,
    /// Logs of finished jobs don't change, so each is read once.
    job_logs: HashMap<ActionsJob, CheckLog>,
    searches: Batch<QueuedSearch>,
    reads: Batch<QueuedRead>,
}

/// Requests waiting to go out together in one GraphQL request.
struct Batch<T> {
    /// Lookups that may still add requests, so the batch waits for them.
    preparing: usize,
    queued: Vec<T>,
    /// Sends the batch anyway after `MAX_BATCH_WAIT`, so one slow lookup
    /// doesn't hold the others back.
    deadline: Option<Task<()>>,
}

impl<T> Default for Batch<T> {
    fn default() -> Self {
        Self {
            preparing: 0,
            queued: Vec::new(),
            deadline: None,
        }
    }
}

enum BatchReadiness {
    Empty,
    Waiting,
    NeedsDeadline,
    Ready,
}

impl<T> Batch<T> {
    fn readiness(&mut self) -> BatchReadiness {
        if self.queued.is_empty() {
            self.deadline = None;
            BatchReadiness::Empty
        } else if self.preparing == 0 {
            BatchReadiness::Ready
        } else if self.deadline.is_none() {
            BatchReadiness::NeedsDeadline
        } else {
            BatchReadiness::Waiting
        }
    }

    fn take(&mut self) -> Vec<T> {
        self.deadline = None;
        std::mem::take(&mut self.queued)
    }
}

#[derive(Clone, Copy)]
enum BatchKind {
    Searches,
    Reads,
}

impl ClientState {
    fn readiness(&mut self, kind: BatchKind) -> BatchReadiness {
        match kind {
            BatchKind::Searches => self.searches.readiness(),
            BatchKind::Reads => self.reads.readiness(),
        }
    }

    fn ticket_finished(&mut self, kind: BatchKind) {
        let preparing = match kind {
            BatchKind::Searches => &mut self.searches.preparing,
            BatchKind::Reads => &mut self.reads.preparing,
        };
        *preparing = preparing.saturating_sub(1);
    }
}

struct QueuedSearch {
    repository: GitHubRepository,
    head: SharedString,
    token: String,
    respond: oneshot::Sender<Result<BranchSearch>>,
}

struct QueuedRead {
    key: PullRequestKey,
    token: String,
    respond: oneshot::Sender<Result<Option<PullRequest>>>,
}

/// A lookup that may add requests to a batch. The batch goes out once every
/// ticket has either added its requests or been dropped.
struct Ticket {
    client: Arc<Client>,
    kind: BatchKind,
    done: bool,
}

impl Ticket {
    fn new(client: &Arc<Client>, kind: BatchKind) -> Self {
        {
            let mut state = client.state.lock();
            match kind {
                BatchKind::Searches => state.searches.preparing += 1,
                BatchKind::Reads => state.reads.preparing += 1,
            }
        }
        Self {
            client: client.clone(),
            kind,
            done: false,
        }
    }

    fn queue(&mut self, queue: impl FnOnce(&mut ClientState)) {
        {
            let mut state = self.client.state.lock();
            state.ticket_finished(self.kind);
            queue(&mut state);
        }
        self.done = true;
        self.client.send_batch_when_ready(self.kind);
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        self.client.state.lock().ticket_finished(self.kind);
        self.client.send_batch_when_ready(self.kind);
    }
}

/// A lookup that may search for a branch. Lookups that start together send
/// their searches in one request.
pub(crate) struct SearchTicket(Ticket);

impl SearchTicket {
    /// Searches the repository, and its fork parent, for pull requests from
    /// the branch `head`, newest first.
    pub async fn search(
        mut self,
        repository: &GitHubRepository,
        head: &SharedString,
        token: &str,
    ) -> Result<BranchSearch> {
        let (respond, response) = oneshot::channel();
        self.0.queue(|state| {
            state.searches.queued.push(QueuedSearch {
                repository: repository.clone(),
                head: head.clone(),
                token: token.to_string(),
                respond,
            })
        });
        response
            .await
            .map_err(|_| anyhow!("the branch search was cancelled"))?
    }
}

/// A lookup that may read pull requests by number. Lookups that start
/// together, such as polls that are due at the same time, send their reads in
/// one request.
pub(crate) struct ReadTicket(Ticket);

impl ReadTicket {
    /// Reads each pull request by number with its token. A result is `None`
    /// when GitHub has no such pull request, or the repository isn't visible
    /// with that token.
    pub async fn read(
        mut self,
        reads: Vec<(PullRequestKey, String)>,
    ) -> Vec<(PullRequestKey, Result<Option<PullRequest>>)> {
        let mut responses = Vec::with_capacity(reads.len());
        self.0.queue(|state| {
            for (key, token) in reads {
                let (respond, response) = oneshot::channel();
                responses.push((key.clone(), response));
                state.reads.queued.push(QueuedRead {
                    key,
                    token,
                    respond,
                });
            }
        });
        let mut results = Vec::with_capacity(responses.len());
        for (key, response) in responses {
            let result = response
                .await
                .map_err(|_| anyhow!("the pull request read was cancelled"))
                .and_then(|result| result);
            results.push((key, result));
        }
        results
    }
}

/// The pull requests whose head branch has a given name, in the push
/// remote's repository and in its fork parent.
pub(crate) struct BranchSearch {
    pub default_branch: Option<SharedString>,
    pub own: Vec<PullRequest>,
    pub parent: Vec<PullRequest>,
}

impl Client {
    pub fn new(dependencies: GitHubDependencies, executor: BackgroundExecutor) -> Self {
        Self {
            dependencies,
            executor,
            state: Mutex::default(),
        }
    }

    /// Finds a token for `host`: a token saved in the keychain, then the
    /// environment variables for that kind of host, then `gh auth token`.
    pub async fn token(&self, host: &SharedString, cx: &AsyncApp) -> Option<String> {
        if let Some(token) = self.saved_token(host, cx).await {
            return Some(token);
        }

        for name in self.env_token_names(host, cx) {
            if let Some(token) = (self.dependencies.env_var)(name).and_then(non_empty) {
                return Some(token);
            }
        }

        self.gh_token(host).await
    }

    /// The environment variables that may hold a token for `host`. A host
    /// counts as GitHub also when only its name contains "github", and a
    /// remote URL can name any host, so environment tokens go only to hosts
    /// the user named: github.com, *.ghe.com, GitHub hosts in the user's
    /// `git_hosting_providers` setting and `GH_HOST`. Project settings don't
    /// count, as a repository could bring them.
    fn env_token_names(&self, host: &str, cx: &AsyncApp) -> &'static [&'static str] {
        const GITHUB_COM: &[&str] = &["GH_TOKEN", "GITHUB_TOKEN"];
        const ENTERPRISE: &[&str] = &["GH_ENTERPRISE_TOKEN", "GITHUB_ENTERPRISE_TOKEN"];
        const GHE_COM: &[&str] = &[
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "GH_ENTERPRISE_TOKEN",
            "GITHUB_ENTERPRISE_TOKEN",
        ];
        if host == "github.com" {
            return GITHUB_COM;
        }
        if host.ends_with(".ghe.com") {
            return GHE_COM;
        }
        let is_gh_host = (self.dependencies.env_var)("GH_HOST")
            .and_then(|gh_host| parse_host(&gh_host).ok())
            .is_some_and(|gh_host| gh_host.eq_ignore_ascii_case(host));
        if is_gh_host || cx.update(|cx| is_github_host_in_user_settings(host, cx)) {
            ENTERPRISE
        } else {
            &[]
        }
    }

    /// Saves a token for `host` in the keychain. Lookups use it right away.
    pub async fn save_token(&self, host: &SharedString, token: &str, cx: &AsyncApp) -> Result<()> {
        let token = non_empty(token.to_string()).context("The token is empty")?;
        self.dependencies
            .credentials_provider
            .write_credentials(
                &token_credentials_url(host),
                TOKEN_CREDENTIALS_USERNAME,
                token.as_bytes(),
                cx,
            )
            .await
            .with_context(|| format!("Couldn't save the token for {host} in the keychain"))?;
        let mut state = self.state.lock();
        state.saved_tokens.insert(host.clone(), Some(token));
        state.gh_tokens.remove(host);
        Ok(())
    }

    /// Deletes the token saved for `host`. Lookups fall back to the
    /// environment variables and `gh`, which is asked again.
    pub async fn delete_token(&self, host: &SharedString, cx: &AsyncApp) -> Result<()> {
        self.dependencies
            .credentials_provider
            .delete_credentials(&token_credentials_url(host), cx)
            .await
            .with_context(|| format!("Couldn't delete the token for {host} from the keychain"))?;
        let mut state = self.state.lock();
        state.saved_tokens.insert(host.clone(), None);
        state.gh_tokens.remove(host);
        Ok(())
    }

    async fn saved_token(&self, host: &SharedString, cx: &AsyncApp) -> Option<String> {
        if let Some(token) = self.state.lock().saved_tokens.get(host) {
            return token.clone();
        }
        let token = match self
            .dependencies
            .credentials_provider
            .read_credentials(&token_credentials_url(host), cx)
            .await
        {
            Ok(credentials) => credentials
                .and_then(|(_, token)| String::from_utf8(token).ok())
                .and_then(non_empty),
            Err(error) => {
                log::warn!("failed to read the saved GitHub token for {host}: {error:#}");
                None
            }
        };
        self.state
            .lock()
            .saved_tokens
            .insert(host.clone(), token.clone());
        token
    }

    async fn gh_token(&self, host: &SharedString) -> Option<String> {
        let now = self.executor.now();
        if let Some((fetched_at, token)) = self.state.lock().gh_tokens.get(host)
            && now.duration_since(*fetched_at) < GH_TOKEN_CACHE_DURATION
        {
            return token.clone();
        }

        let token = futures::select_biased! {
            token = self.dependencies.gh.auth_token(host).fuse() => match token {
                Ok(token) => token.and_then(non_empty),
                Err(error) => {
                    log::warn!("`gh auth token --hostname {host}` failed: {error:#}");
                    None
                }
            },
            _ = self.executor.timer(GH_TIMEOUT).fuse() => {
                log::warn!("`gh auth token --hostname {host}` timed out");
                None
            }
        };
        self.state
            .lock()
            .gh_tokens
            .insert(host.clone(), (self.executor.now(), token.clone()));
        token
    }

    /// Registers a lookup that may search for a branch soon. Searches of
    /// lookups that start together go out in one request.
    pub fn search_ticket(self: &Arc<Self>) -> SearchTicket {
        SearchTicket(Ticket::new(self, BatchKind::Searches))
    }

    /// Registers a lookup that may read pull requests by number soon. Reads
    /// of lookups that start together go out in one request.
    pub fn read_ticket(self: &Arc<Self>) -> ReadTicket {
        ReadTicket(Ticket::new(self, BatchKind::Reads))
    }

    fn send_batch_when_ready(self: &Arc<Self>, kind: BatchKind) {
        let mut state = self.state.lock();
        match state.readiness(kind) {
            BatchReadiness::Empty | BatchReadiness::Waiting => {}
            BatchReadiness::NeedsDeadline => {
                let client = Arc::downgrade(self);
                let executor = self.executor.clone();
                let deadline = Some(self.executor.spawn(async move {
                    executor.timer(MAX_BATCH_WAIT).await;
                    if let Some(client) = client.upgrade() {
                        client.send_batch(kind);
                    }
                }));
                match kind {
                    BatchKind::Searches => state.searches.deadline = deadline,
                    BatchKind::Reads => state.reads.deadline = deadline,
                }
            }
            BatchReadiness::Ready => {
                drop(state);
                self.send_batch(kind);
            }
        }
    }

    fn send_batch(self: &Arc<Self>, kind: BatchKind) {
        match kind {
            BatchKind::Searches => {
                let queued = self.state.lock().searches.take();
                let groups = group_by_host_and_token(queued, |search| {
                    (&search.repository.host, &search.token)
                });
                for group in groups {
                    let client = self.clone();
                    self.executor
                        .spawn(async move { client.search_branches(group).await })
                        .detach();
                }
            }
            BatchKind::Reads => {
                let queued = self.state.lock().reads.take();
                let groups = group_by_host_and_token(queued, |read| {
                    (&read.key.repository.host, &read.token)
                });
                for group in groups {
                    let client = self.clone();
                    self.executor
                        .spawn(async move { client.read_pull_requests(group).await })
                        .detach();
                }
            }
        }
    }

    async fn search_branches(&self, mut searches: Vec<QueuedSearch>) {
        if searches.len() == 1
            && let Some(search) = searches.pop()
        {
            let result = self
                .search_branch(&search.repository, &search.head, &search.token)
                .await;
            search.respond.send(result).ok();
            return;
        }
        let Some(first) = searches.first() else {
            return;
        };
        let host = first.repository.host.clone();
        let token = first.token.clone();
        let mut variables = serde_json::Map::new();
        for (index, search) in searches.iter().enumerate() {
            variables.insert(format!("owner{index}"), json!(search.repository.owner));
            variables.insert(format!("name{index}"), json!(search.repository.name));
            variables.insert(format!("head{index}"), json!(search.head));
        }
        let result = self
            .graphql::<HashMap<String, Option<RepositoryNode>>>(
                &host,
                &token,
                &batched_branch_pull_requests_query(searches.len()),
                serde_json::Value::Object(variables),
            )
            .await;
        match result {
            Ok(mut data) => {
                for (index, search) in searches.into_iter().enumerate() {
                    let node = data.remove(&format!("b{index}")).flatten();
                    let result = self
                        .branch_search_from(node, &search.repository, &search.token)
                        .await;
                    search.respond.send(result).ok();
                }
            }
            Err(error) => {
                let message = format!("{error:#}");
                for search in searches {
                    search.respond.send(Err(anyhow!(message.clone()))).ok();
                }
            }
        }
    }

    async fn read_pull_requests(&self, mut reads: Vec<QueuedRead>) {
        if reads.len() == 1
            && let Some(read) = reads.pop()
        {
            let result = self.pull_request(&read.key, &read.token).await;
            read.respond.send(result).ok();
            return;
        }
        let Some(first) = reads.first() else {
            return;
        };
        let host = first.key.repository.host.clone();
        let token = first.token.clone();
        let mut variables = serde_json::Map::new();
        for (index, read) in reads.iter().enumerate() {
            variables.insert(format!("owner{index}"), json!(read.key.repository.owner));
            variables.insert(format!("name{index}"), json!(read.key.repository.name));
            variables.insert(format!("number{index}"), json!(read.key.number));
        }
        let result = self
            .graphql::<HashMap<String, Option<PullRequestRepositoryNode>>>(
                &host,
                &token,
                &batched_pull_requests_by_number_query(reads.len()),
                serde_json::Value::Object(variables),
            )
            .await;
        match result {
            Ok(mut data) => {
                for (index, read) in reads.into_iter().enumerate() {
                    let node = data
                        .remove(&format!("p{index}"))
                        .flatten()
                        .and_then(|repository| repository.pull_request);
                    let result = self
                        .pull_request_from(node, &read.key.repository, &read.token)
                        .await;
                    read.respond.send(result).ok();
                }
            }
            Err(error) => {
                let message = format!("{error:#}");
                for read in reads {
                    read.respond.send(Err(anyhow!(message.clone()))).ok();
                }
            }
        }
    }

    async fn search_branch(
        &self,
        repository: &GitHubRepository,
        head: &str,
        token: &str,
    ) -> Result<BranchSearch> {
        let data: BranchPullRequestsData = self
            .graphql(
                &repository.host,
                token,
                &format!("{BRANCH_PULL_REQUESTS_QUERY}{PULL_REQUEST_FIELDS_FRAGMENT}"),
                json!({
                    "owner": repository.owner,
                    "name": repository.name,
                    "head": head,
                }),
            )
            .await?;
        self.branch_search_from(data.repository, repository, token)
            .await
    }

    /// Reads a pull request by its number. `None` when GitHub has no such
    /// pull request, or the repository isn't visible with this token.
    pub async fn pull_request(
        &self,
        key: &PullRequestKey,
        token: &str,
    ) -> Result<Option<PullRequest>> {
        let data: PullRequestByNumberData = self
            .graphql(
                &key.repository.host,
                token,
                &format!("{PULL_REQUEST_BY_NUMBER_QUERY}{PULL_REQUEST_FIELDS_FRAGMENT}"),
                json!({
                    "owner": key.repository.owner,
                    "name": key.repository.name,
                    "number": key.number,
                }),
            )
            .await?;
        let node = data
            .repository
            .and_then(|repository| repository.pull_request);
        self.pull_request_from(node, &key.repository, token).await
    }

    async fn pull_request_from(
        &self,
        node: Option<PullRequestNode>,
        repository: &GitHubRepository,
        token: &str,
    ) -> Result<Option<PullRequest>> {
        let Some(node) = node else {
            return Ok(None);
        };
        let (mut pull_request, next_page) = node.into_pull_request(repository);
        self.count_remaining_review_conversations(&mut pull_request, next_page, token)
            .await?;
        Ok(Some(pull_request))
    }

    async fn branch_search_from(
        &self,
        node: Option<RepositoryNode>,
        repository: &GitHubRepository,
        token: &str,
    ) -> Result<BranchSearch> {
        let Some(node) = node else {
            return Ok(BranchSearch {
                default_branch: None,
                own: Vec::new(),
                parent: Vec::new(),
            });
        };
        let own = self
            .complete_all(pull_requests_from(node.pull_requests, repository), token)
            .await?;
        let parent = match node.parent {
            Some(parent) => {
                let parent_repository =
                    GitHubRepository::new(repository.host.clone(), parent.owner.login, parent.name);
                self.complete_all(
                    pull_requests_from(parent.pull_requests, &parent_repository),
                    token,
                )
                .await?
            }
            None => Vec::new(),
        };
        Ok(BranchSearch {
            default_branch: node.default_branch_ref.map(|branch| branch.name.into()),
            own,
            parent,
        })
    }

    async fn complete_all(
        &self,
        pull_requests: Vec<(PullRequest, Option<String>)>,
        token: &str,
    ) -> Result<Vec<PullRequest>> {
        let mut complete = Vec::with_capacity(pull_requests.len());
        for (mut pull_request, next_page) in pull_requests {
            self.count_remaining_review_conversations(&mut pull_request, next_page, token)
                .await?;
            complete.push(pull_request);
        }
        Ok(complete)
    }

    /// Adds the unresolved Review Conversations on the pages after the first
    /// one, which the pull request fields include, starting at `cursor`.
    async fn count_remaining_review_conversations(
        &self,
        pull_request: &mut PullRequest,
        mut cursor: Option<String>,
        token: &str,
    ) -> Result<()> {
        let key = &pull_request.key;
        while let Some(after) = cursor.take() {
            let data: ReviewThreadsData = self
                .graphql(
                    &key.repository.host,
                    token,
                    REVIEW_THREADS_QUERY,
                    json!({
                        "owner": key.repository.owner,
                        "name": key.repository.name,
                        "number": key.number,
                        "after": after,
                    }),
                )
                .await?;
            let Some(review_threads) = data
                .repository
                .and_then(|repository| repository.pull_request)
                .map(|pull_request| pull_request.review_threads)
            else {
                break;
            };
            pull_request.unresolved_review_conversations += review_threads.unresolved_count();
            cursor = review_threads.next_page();
        }
        Ok(())
    }

    /// Whether `tip` is the pull request's head or one of its ancestors, so the
    /// branch has no work the pull request lacks. Compared in the head
    /// repository; a commit GitHub doesn't know counts as new work.
    pub async fn tip_is_in_pull_request(
        &self,
        pull_request: &PullRequest,
        tip: &SharedString,
        token: &str,
    ) -> Result<bool> {
        if pull_request.head_sha == *tip {
            return Ok(true);
        }
        let cache_key = (pull_request.key.clone(), tip.clone());
        if let Some(contained) = self.state.lock().tip_in_pull_request.get(&cache_key) {
            return Ok(*contained);
        }
        let head_repository = pull_request
            .head_repository
            .as_ref()
            .unwrap_or(&pull_request.key.repository);
        let path = format!(
            "repos/{}/{}/compare/{}...{}?per_page=1",
            head_repository.owner, head_repository.name, pull_request.head_sha, tip
        );
        let response = self
            .send(&head_repository.host, token, Method::GET, &path, None)
            .await?;
        let contained = match response.status {
            StatusCode::NOT_FOUND => false,
            status if status.is_success() => {
                let comparison: Comparison = serde_json::from_slice(&response.body)
                    .context("failed to parse GitHub's comparison")?;
                matches!(comparison.status.as_str(), "identical" | "behind")
            }
            status => bail!("GitHub compare failed with {status}"),
        };
        self.state
            .lock()
            .tip_in_pull_request
            .insert(cache_key, contained);
        Ok(contained)
    }

    /// Reads every check on a pull request's head commit, with the log tail
    /// of each failed GitHub Actions job. `None` when GitHub has no such pull
    /// request, or it isn't visible with this token.
    pub async fn checks(
        &self,
        key: &PullRequestKey,
        token: &str,
    ) -> Result<Option<PullRequestChecks>> {
        let host = &key.repository.host;
        let mut head = None;
        let mut checks = Vec::new();
        let mut cursor = None;
        loop {
            let data: ChecksData = self
                .graphql(
                    host,
                    token,
                    PULL_REQUEST_CHECKS_QUERY,
                    json!({
                        "owner": key.repository.owner,
                        "name": key.repository.name,
                        "number": key.number,
                        "after": cursor.take(),
                    }),
                )
                .await?;
            let Some(page) = data.into_page() else {
                return Ok(None);
            };
            head.get_or_insert_with(|| {
                (
                    SharedString::from(page.head_ref_name.clone()),
                    SharedString::from(page.head_ref_oid.clone()),
                )
            });
            let (contexts, next_page) = page.into_contexts();
            checks.extend(contexts.into_iter().map(|context| context.into_check(host)));
            cursor = next_page;
            if cursor.is_none() {
                break;
            }
        }
        for check in &mut checks {
            if check.state == crate::checks::CheckState::Failed
                && let Some(job) = &check.actions_job
            {
                check.log = Some(self.job_log(job, token).await);
            }
        }
        sort_checks(&mut checks);
        let (head_ref_name, head_sha) = head.unwrap_or_default();
        Ok(Some(PullRequestChecks {
            head_ref_name,
            head_sha,
            checks,
        }))
    }

    /// The end of a finished GitHub Actions job's log. GitHub answers with a
    /// redirect to a short-lived download URL, which is read without the token.
    async fn job_log(&self, job: &ActionsJob, token: &str) -> CheckLog {
        if let Some(log) = self.state.lock().job_logs.get(job) {
            return log.clone();
        }
        let log = match self.download_job_log(job, token).await {
            Ok(Some((log, cut_at_start))) => CheckLog::Tail(log_tail(&log, cut_at_start)),
            Ok(None) => CheckLog::Missing,
            Err(error) => {
                log::error!(
                    "failed to read the log of job {} in {}/{}: {error:#}",
                    job.id,
                    job.repository.owner,
                    job.repository.name
                );
                return CheckLog::Unreadable(format!("{error:#}").into());
            }
        };
        self.state.lock().job_logs.insert(job.clone(), log.clone());
        log
    }

    /// The log's last [`LOG_DOWNLOAD_MAX_BYTES`], and whether its start was
    /// left out. `None` when GitHub has no log for the job.
    async fn download_job_log(
        &self,
        job: &ActionsJob,
        token: &str,
    ) -> Result<Option<(Vec<u8>, bool)>> {
        let path = format!(
            "repos/{}/{}/actions/jobs/{}/logs",
            job.repository.owner, job.repository.name, job.id
        );
        let response = self
            .send_with_redirects(
                &job.repository.host,
                token,
                Method::GET,
                &path,
                None,
                Some(RedirectPolicy::NoFollow),
            )
            .await?;
        let location = match response.status {
            StatusCode::NOT_FOUND | StatusCode::GONE => return Ok(None),
            status if status.is_redirection() => response
                .headers
                .get("location")
                .and_then(|location| location.to_str().ok())
                .context("GitHub's log redirect has no location")?
                .to_string(),
            status if status.is_success() => {
                let cut_at_start = response.body.len() > LOG_DOWNLOAD_MAX_BYTES;
                let start = response.body.len().saturating_sub(LOG_DOWNLOAD_MAX_BYTES);
                return Ok(Some((response.body[start..].to_vec(), cut_at_start)));
            }
            status => bail!("GitHub returned {status} for the job's log"),
        };

        let request = Request::builder()
            .method(Method::GET)
            .uri(&location)
            .body(AsyncBody::empty())?;
        let mut response = self.dependencies.http_client.send(request).await?;
        match response.status() {
            StatusCode::NOT_FOUND | StatusCode::GONE => return Ok(None),
            status if !status.is_success() => {
                bail!("the log download returned {status}")
            }
            _ => {}
        }
        let mut log = Vec::new();
        let mut cut_at_start = false;
        let mut buffer = vec![0; 64 * 1024];
        loop {
            let read = response
                .body_mut()
                .read(&mut buffer)
                .await
                .context("failed to download the job's log")?;
            if read == 0 {
                break;
            }
            log.extend_from_slice(&buffer[..read]);
            if log.len() > 2 * LOG_DOWNLOAD_MAX_BYTES {
                log.drain(..log.len() - LOG_DOWNLOAD_MAX_BYTES);
                cut_at_start = true;
            }
        }
        if log.len() > LOG_DOWNLOAD_MAX_BYTES {
            log.drain(..log.len() - LOG_DOWNLOAD_MAX_BYTES);
            cut_at_start = true;
        }
        Ok(Some((log, cut_at_start)))
    }

    /// Reads every Review Conversation, with all its comments, and every PR
    /// Comment of a pull request, page by page.
    pub async fn discussion(
        &self,
        key: &PullRequestKey,
        token: &str,
    ) -> Result<PullRequestDiscussion> {
        let host = &key.repository.host;
        let pull_request_variables = |after: Option<String>| {
            json!({
                "owner": key.repository.owner,
                "name": key.repository.name,
                "number": key.number,
                "after": after,
            })
        };

        let mut review_conversations = Vec::new();
        let mut cursor = None;
        loop {
            let data: DiscussionData<ReviewConversationsPage> = self
                .graphql(
                    host,
                    token,
                    &format!("{REVIEW_CONVERSATIONS_QUERY}{REVIEW_CONVERSATION_FIELDS_FRAGMENT}"),
                    pull_request_variables(cursor.take()),
                )
                .await?;
            let Some(page) = data.into_page() else {
                break;
            };
            for node in page.review_threads.nodes.into_iter().flatten() {
                review_conversations.push(self.complete_conversation(host, node, token).await?);
            }
            cursor = page.review_threads.page_info.next_page();
            if cursor.is_none() {
                break;
            }
        }

        let mut pr_comments = Vec::new();
        loop {
            let data: DiscussionData<PrCommentsPage> = self
                .graphql(
                    host,
                    token,
                    PR_COMMENTS_QUERY,
                    pull_request_variables(cursor.take()),
                )
                .await?;
            let Some(page) = data.into_page() else {
                break;
            };
            pr_comments.extend(
                page.comments
                    .nodes
                    .into_iter()
                    .flatten()
                    .map(CommentNode::into_comment),
            );
            cursor = page.comments.page_info.next_page();
            if cursor.is_none() {
                break;
            }
        }

        Ok(PullRequestDiscussion {
            review_conversations,
            pr_comments,
        })
    }

    /// Reads the comments of a Review Conversation after the first page.
    async fn complete_conversation(
        &self,
        host: &SharedString,
        node: ReviewConversationNode,
        token: &str,
    ) -> Result<ReviewConversation> {
        let mut cursor = node.comments.page_info.next_page();
        let mut conversation = node.into_review_conversation();
        while let Some(after) = cursor.take() {
            let data: ConversationCommentsData = self
                .graphql(
                    host,
                    token,
                    CONVERSATION_COMMENTS_QUERY,
                    json!({ "id": conversation.id, "after": after }),
                )
                .await?;
            let Some(node) = data.node else {
                break;
            };
            conversation.comments.extend(
                node.comments
                    .nodes
                    .into_iter()
                    .flatten()
                    .map(CommentNode::into_comment),
            );
            cursor = node.comments.page_info.next_page();
        }
        Ok(conversation)
    }

    /// The login of the user the token belongs to.
    pub async fn viewer_login(&self, host: &SharedString, token: &str) -> Result<SharedString> {
        let cache_key = (host.clone(), token.to_string());
        if let Some(login) = self.state.lock().viewer_logins.get(&cache_key) {
            return Ok(login.clone());
        }
        let data: ViewerData = self.graphql(host, token, VIEWER_QUERY, json!({})).await?;
        let login = SharedString::from(data.viewer.login);
        self.state
            .lock()
            .viewer_logins
            .insert(cache_key, login.clone());
        Ok(login)
    }

    /// Adds a comment to a Review Conversation.
    pub async fn reply_to_review_conversation(
        &self,
        host: &SharedString,
        conversation_id: &str,
        body: &str,
        token: &str,
    ) -> Result<()> {
        self.mutate(
            host,
            token,
            "reply to",
            ADD_REPLY_MUTATION,
            json!({ "threadId": conversation_id, "body": body }),
        )
        .await
    }

    pub async fn set_review_conversation_resolved(
        &self,
        host: &SharedString,
        conversation_id: &str,
        resolved: bool,
        token: &str,
    ) -> Result<()> {
        let (verb, mutation) = if resolved {
            ("resolve", RESOLVE_MUTATION)
        } else {
            ("unresolve", UNRESOLVE_MUTATION)
        };
        self.mutate(
            host,
            token,
            verb,
            mutation,
            json!({ "threadId": conversation_id }),
        )
        .await
    }

    /// Sends a mutation on a Review Conversation. Any error GitHub reports
    /// fails it, with a message for the user.
    async fn mutate(
        &self,
        host: &SharedString,
        token: &str,
        verb: &str,
        mutation: &str,
        variables: serde_json::Value,
    ) -> Result<()> {
        let body = serde_json::to_vec(&json!({ "query": mutation, "variables": variables }))?;
        let response = self
            .send(host, token, Method::POST, "graphql", Some(body))
            .await?;
        if response.status == StatusCode::FORBIDDEN {
            bail!(
                "You don't have permission to {verb} this Review Conversation: {}",
                String::from_utf8_lossy(&response.body)
            );
        }
        if !response.status.is_success() {
            bail!(
                "GitHub couldn't {verb} the Review Conversation ({}): {}",
                response.status,
                String::from_utf8_lossy(&response.body)
            );
        }
        let response: GraphQlResponse<serde_json::Value> =
            serde_json::from_slice(&response.body)
                .with_context(|| format!("failed to parse GitHub's response from {host}"))?;
        let Some(error) = response.errors.into_iter().next() else {
            return Ok(());
        };
        match error.kind.as_deref() {
            Some("NOT_FOUND") => bail!("This Review Conversation no longer exists on GitHub."),
            Some("FORBIDDEN") => bail!(
                "You don't have permission to {verb} this Review Conversation: {}",
                error.message
            ),
            _ => bail!(
                "GitHub couldn't {verb} the Review Conversation: {}",
                error.message
            ),
        }
    }

    /// Reads the repository's branches and its fork parent's, if it has one.
    /// `None` when GitHub has no such repository, or it isn't visible with this token.
    pub async fn repository_with_parent(
        &self,
        repository: &GitHubRepository,
        token: &str,
    ) -> Result<Option<RepositoryWithParent>> {
        let data: RepositoryWithParentData = self
            .graphql(
                &repository.host,
                token,
                REPOSITORY_WITH_PARENT_QUERY,
                json!({ "owner": repository.owner, "name": repository.name }),
            )
            .await?;
        Ok(data.repository.map(|node| RepositoryWithParent {
            branches: repository_branches(node.default_branch_ref, node.refs),
            parent: node.parent.map(|parent| {
                (
                    GitHubRepository::new(repository.host.clone(), parent.owner.login, parent.name),
                    repository_branches(parent.default_branch_ref, parent.refs),
                )
            }),
        }))
    }

    /// The most recently updated open pull requests of a repository, then
    /// those of its fork parent.
    pub async fn open_pull_requests(
        &self,
        repository: &GitHubRepository,
        token: &str,
    ) -> Result<Vec<PullRequestChoice>> {
        let data: OpenPullRequestsData = self
            .graphql(
                &repository.host,
                token,
                OPEN_PULL_REQUESTS_QUERY,
                json!({ "owner": repository.owner, "name": repository.name }),
            )
            .await?;
        let Some(node) = data.repository else {
            bail!(
                "{}/{} wasn't found on {}, or your token can't see it.",
                repository.owner,
                repository.name,
                repository.host
            );
        };
        let choices = |repository: GitHubRepository, nodes: Vec<PullRequestChoiceNode>| {
            nodes.into_iter().map(move |node| PullRequestChoice {
                key: PullRequestKey {
                    repository: repository.clone(),
                    number: node.number,
                },
                title: node.title.into(),
                head_ref_name: node.head_ref_name.into(),
            })
        };
        let mut result = choices(repository.clone(), node.pull_requests.nodes).collect::<Vec<_>>();
        if let Some(parent) = node.parent {
            let parent_repository =
                GitHubRepository::new(repository.host.clone(), parent.owner.login, parent.name);
            result.extend(choices(parent_repository, parent.pull_requests.nodes));
        }
        Ok(result)
    }

    /// Opens a pull request in `request.target`.
    pub async fn create_pull_request(
        &self,
        request: &NewPullRequest,
        token: &str,
    ) -> Result<PullRequest, CreatePullRequestError> {
        let target = &request.target;
        let body = serde_json::to_vec(&json!({
            "title": request.title,
            "body": request.body,
            "head": request.head,
            "base": request.base,
            "draft": request.draft,
        }))
        .map_err(|error| CreatePullRequestError::Other(error.to_string()))?;
        let path = format!("repos/{}/{}/pulls", target.owner, target.name);
        let response = self
            .send(&target.host, token, Method::POST, &path, Some(body))
            .await
            .map_err(|error| CreatePullRequestError::Other(format!("{error:#}")))?;
        if response.status.is_success() {
            let node: RestPullRequest = serde_json::from_slice(&response.body).map_err(|error| {
                CreatePullRequestError::Other(format!(
                    "GitHub created the pull request, but its response couldn't be read: {error}"
                ))
            })?;
            return Ok(node.into_pull_request(target));
        }
        let error = serde_json::from_slice::<RestError>(&response.body).ok();
        Err(match response.status {
            StatusCode::UNPROCESSABLE_ENTITY => {
                let mut messages = error
                    .as_ref()
                    .map(|error| {
                        error
                            .errors
                            .iter()
                            .filter_map(RestErrorDetail::message)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                if messages.is_empty() {
                    messages.extend(error.map(|error| error.message));
                }
                CreatePullRequestError::Invalid(messages)
            }
            StatusCode::FORBIDDEN => CreatePullRequestError::NoPermission(target.clone()),
            StatusCode::NOT_FOUND => CreatePullRequestError::NotFound(target.clone()),
            status => CreatePullRequestError::Other(format!(
                "GitHub returned {status}: {}",
                error.map_or_else(
                    || String::from_utf8_lossy(&response.body).into_owned(),
                    |error| error.message
                )
            )),
        })
    }

    async fn graphql<T: for<'de> Deserialize<'de>>(
        &self,
        host: &SharedString,
        token: &str,
        query: &str,
        variables: serde_json::Value,
    ) -> Result<T> {
        let body = serde_json::to_vec(&json!({ "query": query, "variables": variables }))?;
        let response = self
            .send(host, token, Method::POST, "graphql", Some(body))
            .await?;
        if !response.status.is_success() {
            bail!(
                "GitHub request to {host} failed with {}: {}",
                response.status,
                String::from_utf8_lossy(&response.body)
            );
        }
        let response: GraphQlResponse<T> = serde_json::from_slice(&response.body)
            .with_context(|| format!("failed to parse GitHub's response from {host}"))?;
        match response.data {
            Some(data) => Ok(data),
            None => Err(anyhow!(
                "GitHub request to {host} failed: {}",
                response
                    .errors
                    .iter()
                    .map(|error| error.message.as_str())
                    .collect::<Vec<_>>()
                    .join("; ")
            )),
        }
    }

    /// Sends a request, first waiting out any rate limit GitHub reported for
    /// the host, and retrying when the response itself is rate limited.
    pub(crate) async fn send(
        &self,
        host: &SharedString,
        token: &str,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
    ) -> Result<RawResponse> {
        self.send_with_redirects(host, token, method, path, body, None)
            .await
    }

    async fn send_with_redirects(
        &self,
        host: &SharedString,
        token: &str,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
        redirects: Option<RedirectPolicy>,
    ) -> Result<RawResponse> {
        let url = if path == "graphql" {
            graphql_url(host)
        } else {
            rest_url(host, path)
        };
        loop {
            let rate_limited_until = self.state.lock().rate_limited_until.get(host).copied();
            if let Some(until) = rate_limited_until {
                let now = self.executor.now();
                if until > now {
                    self.executor.timer(until - now).await;
                }
            }

            let request = Request::builder()
                .method(method.clone())
                .uri(&url)
                .header("Authorization", format!("Bearer {token}"))
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-28")
                .header("Content-Type", "application/json")
                .when_some(redirects.clone(), |request, redirects| {
                    request.follow_redirects(redirects)
                })
                .body(match &body {
                    Some(body) => AsyncBody::from(body.clone()),
                    None => AsyncBody::empty(),
                })?;
            let mut response = self.dependencies.http_client.send(request).await?;
            let mut response_body = Vec::new();
            response
                .body_mut()
                .read_to_end(&mut response_body)
                .await
                .context("failed to read GitHub's response")?;
            let response = RawResponse {
                status: response.status(),
                headers: response.headers().clone(),
                body: response_body,
            };

            if response.status == StatusCode::UNAUTHORIZED {
                bail!("GitHub rejected the token for {host}");
            }
            if let Some(wait) = rate_limit_wait(&response) {
                log::info!("GitHub rate limit reached for {host}, waiting {wait:?}");
                let until = self.executor.now() + wait;
                self.state
                    .lock()
                    .rate_limited_until
                    .insert(host.clone(), until);
                continue;
            }
            return Ok(response);
        }
    }
}

pub(crate) struct RawResponse {
    pub status: StatusCode,
    headers: HeaderMap,
    pub body: Vec<u8>,
}

/// How long GitHub asks to wait, when the response says a rate limit was hit.
fn rate_limit_wait(response: &RawResponse) -> Option<Duration> {
    let header = |name: &str| {
        response
            .headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
    };
    let remaining_is_zero = header("x-ratelimit-remaining") == Some("0");
    let rate_limited = match response.status {
        StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS => {
            remaining_is_zero || header("retry-after").is_some()
        }
        status if status.is_success() => {
            serde_json::from_slice::<GraphQlResponse<serde_json::Value>>(&response.body).is_ok_and(
                |response| {
                    response
                        .errors
                        .iter()
                        .any(|error| error.kind.as_deref() == Some("RATE_LIMITED"))
                },
            )
        }
        _ => false,
    };
    if !rate_limited {
        return None;
    }

    let wait =
        if let Some(seconds) = header("retry-after").and_then(|value| value.parse::<u64>().ok()) {
            Duration::from_secs(seconds)
        } else if let Some(reset) =
            header("x-ratelimit-reset").and_then(|value| value.parse::<u64>().ok())
        {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            Duration::from_secs(u64::saturating_sub(reset, now))
        } else {
            DEFAULT_RATE_LIMIT_WAIT
        };
    Some(wait.clamp(Duration::from_secs(1), MAX_RATE_LIMIT_WAIT))
}

fn non_empty(token: String) -> Option<String> {
    let token = token.trim();
    (!token.is_empty()).then(|| token.to_string())
}

/// Each pull request, with the cursor of its next page of Review
/// Conversations when there is one.
fn pull_requests_from(
    connection: PullRequestConnection,
    repository: &GitHubRepository,
) -> Vec<(PullRequest, Option<String>)> {
    connection
        .nodes
        .into_iter()
        .flatten()
        .map(|node| node.into_pull_request(repository))
        .collect()
}

const BRANCH_PULL_REQUESTS_QUERY: &str = "
query BranchPullRequests($owner: String!, $name: String!, $head: String!) {
  repository(owner: $owner, name: $name) {
    defaultBranchRef { name }
    pullRequests(headRefName: $head, first: 10, orderBy: {field: CREATED_AT, direction: DESC}) {
      nodes { ...PullRequestFields }
    }
    parent {
      name
      owner { login }
      pullRequests(headRefName: $head, first: 10, orderBy: {field: CREATED_AT, direction: DESC}) {
        nodes { ...PullRequestFields }
      }
    }
  }
}
";

/// Searches several branches at once: `b0`, `b1`, ... are `BranchPullRequests`
/// for `$owner0`, `$name0`, `$head0` and so on.
fn batched_branch_pull_requests_query(count: usize) -> String {
    let parameters = (0..count)
        .map(|index| {
            format!("$owner{index}: String!, $name{index}: String!, $head{index}: String!")
        })
        .collect::<Vec<_>>()
        .join(", ");
    let selections = (0..count)
        .map(|index| {
            format!(
                "  b{index}: repository(owner: $owner{index}, name: $name{index}) {{
    defaultBranchRef {{ name }}
    pullRequests(headRefName: $head{index}, first: 10, orderBy: {{field: CREATED_AT, direction: DESC}}) {{
      nodes {{ ...PullRequestFields }}
    }}
    parent {{
      name
      owner {{ login }}
      pullRequests(headRefName: $head{index}, first: 10, orderBy: {{field: CREATED_AT, direction: DESC}}) {{
        nodes {{ ...PullRequestFields }}
      }}
    }}
  }}
"
            )
        })
        .collect::<String>();
    format!(
        "query BatchedBranchPullRequests({parameters}) {{\n{selections}}}\n{PULL_REQUEST_FIELDS_FRAGMENT}"
    )
}

/// Splits requests into groups that can share a GraphQL request: the same
/// host and token, at most `MAX_BATCH_SIZE` each.
fn group_by_host_and_token<T>(
    queued: Vec<T>,
    host_and_token: impl Fn(&T) -> (&SharedString, &String),
) -> Vec<Vec<T>> {
    let mut groups = Vec::<Vec<T>>::new();
    for request in queued {
        match groups.iter_mut().find(|group| {
            group.len() < MAX_BATCH_SIZE
                && group
                    .first()
                    .is_some_and(|first| host_and_token(first) == host_and_token(&request))
        }) {
            Some(group) => group.push(request),
            None => groups.push(vec![request]),
        }
    }
    groups
}

/// Reads `count` pull requests by number, aliased `p0`, `p1`, and so on.
fn batched_pull_requests_by_number_query(count: usize) -> String {
    let parameters = (0..count)
        .map(|index| format!("$owner{index}: String!, $name{index}: String!, $number{index}: Int!"))
        .collect::<Vec<_>>()
        .join(", ");
    let selections = (0..count)
        .map(|index| {
            format!(
                "  p{index}: repository(owner: $owner{index}, name: $name{index}) {{
    pullRequest(number: $number{index}) {{ ...PullRequestFields }}
  }}
"
            )
        })
        .collect::<String>();
    format!(
        "query BatchedPullRequestsByNumber({parameters}) {{\n{selections}}}\n{PULL_REQUEST_FIELDS_FRAGMENT}"
    )
}

const PULL_REQUEST_FIELDS_FRAGMENT: &str = "
fragment PullRequestFields on PullRequest {
  number
  title
  body
  url
  state
  isDraft
  closedAt
  headRefName
  headRefOid
  headRepository { name owner { login } }
  reviewDecision
  mergeable
  reviewThreads(first: 100) { ...ReviewThreadCounts }
  commits(last: 1) { nodes { commit { statusCheckRollup { state } } } }
}

fragment ReviewThreadCounts on PullRequestReviewThreadConnection {
  pageInfo { hasNextPage endCursor }
  nodes { isResolved }
}
";

const REVIEW_THREADS_QUERY: &str = "
query PullRequestReviewThreads($owner: String!, $name: String!, $number: Int!, $after: String!) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      reviewThreads(first: 100, after: $after) {
        pageInfo { hasNextPage endCursor }
        nodes { isResolved }
      }
    }
  }
}
";

#[derive(Deserialize)]
struct ReviewThreadsData {
    repository: Option<ReviewThreadsRepositoryNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewThreadsRepositoryNode {
    pull_request: Option<ReviewThreadsPullRequestNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewThreadsPullRequestNode {
    review_threads: ReviewThreadConnection,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewThreadConnection {
    page_info: PageInfo,
    nodes: Vec<Option<ReviewThreadNode>>,
}

impl ReviewThreadConnection {
    fn unresolved_count(&self) -> usize {
        self.nodes
            .iter()
            .flatten()
            .filter(|node| !node.is_resolved)
            .count()
    }

    fn next_page(&self) -> Option<String> {
        if self.page_info.has_next_page {
            self.page_info.end_cursor.clone()
        } else {
            None
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

impl PageInfo {
    fn next_page(&self) -> Option<String> {
        if self.has_next_page {
            self.end_cursor.clone()
        } else {
            None
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewThreadNode {
    is_resolved: bool,
}

const PULL_REQUEST_BY_NUMBER_QUERY: &str = "
query PullRequestByNumber($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) { ...PullRequestFields }
  }
}
";

const OPEN_PULL_REQUESTS_QUERY: &str = "
query OpenPullRequests($owner: String!, $name: String!) {
  repository(owner: $owner, name: $name) {
    pullRequests(states: OPEN, first: 30, orderBy: {field: UPDATED_AT, direction: DESC}) {
      nodes { ...PullRequestChoice }
    }
    parent {
      name
      owner { login }
      pullRequests(states: OPEN, first: 30, orderBy: {field: UPDATED_AT, direction: DESC}) {
        nodes { ...PullRequestChoice }
      }
    }
  }
}
fragment PullRequestChoice on PullRequest { number title headRefName }
";

#[derive(Deserialize)]
struct OpenPullRequestsData {
    repository: Option<OpenPullRequestsNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OpenPullRequestsNode {
    pull_requests: PullRequestChoiceConnection,
    parent: Option<OpenPullRequestsParentNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OpenPullRequestsParentNode {
    name: String,
    owner: OwnerNode,
    pull_requests: PullRequestChoiceConnection,
}

#[derive(Deserialize)]
struct PullRequestChoiceConnection {
    nodes: Vec<PullRequestChoiceNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequestChoiceNode {
    number: u64,
    title: String,
    head_ref_name: String,
}

pub(crate) struct RepositoryWithParent {
    pub branches: RepositoryBranches,
    /// The repository this one is a fork of, with its branches.
    pub parent: Option<(GitHubRepository, RepositoryBranches)>,
}

pub(crate) struct RepositoryBranches {
    pub default_branch: Option<SharedString>,
    /// The default branch first, then the others by most recent commit.
    pub branches: Vec<SharedString>,
}

/// The most branches a repository's branch list holds.
pub(crate) const BRANCH_LIST_LIMIT: usize = 100;

fn repository_branches(
    default_branch_ref: Option<RefNode>,
    refs: Option<RefConnection>,
) -> RepositoryBranches {
    let default_branch = default_branch_ref.map(|branch| SharedString::from(branch.name));
    let others = refs
        .map(|refs| refs.nodes)
        .unwrap_or_default()
        .into_iter()
        .flatten()
        .map(|branch| SharedString::from(branch.name))
        .filter(|branch| Some(branch) != default_branch.as_ref());
    let branches = default_branch
        .iter()
        .cloned()
        .chain(others)
        .take(BRANCH_LIST_LIMIT)
        .collect();
    RepositoryBranches {
        default_branch,
        branches,
    }
}

const REPOSITORY_WITH_PARENT_QUERY: &str = "
query RepositoryWithParent($owner: String!, $name: String!) {
  repository(owner: $owner, name: $name) {
    ...RepositoryBranches
    parent {
      name
      owner { login }
      ...RepositoryBranches
    }
  }
}

fragment RepositoryBranches on Repository {
  defaultBranchRef { name }
  refs(refPrefix: \"refs/heads/\", first: 100, orderBy: { field: TAG_COMMIT_DATE, direction: DESC }) {
    nodes { name }
  }
}
";

#[derive(Deserialize)]
struct RepositoryWithParentData {
    repository: Option<RepositoryWithParentNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RepositoryWithParentNode {
    default_branch_ref: Option<RefNode>,
    refs: Option<RefConnection>,
    parent: Option<ParentRepositoryNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ParentRepositoryNode {
    name: String,
    owner: OwnerNode,
    default_branch_ref: Option<RefNode>,
    refs: Option<RefConnection>,
}

#[derive(Deserialize)]
struct RefConnection {
    #[serde(default)]
    nodes: Vec<Option<RefNode>>,
}

/// A pull request as GitHub's REST API returns it.
#[derive(Deserialize)]
struct RestPullRequest {
    number: u64,
    title: String,
    body: Option<String>,
    html_url: String,
    #[serde(default)]
    draft: bool,
    head: RestBranch,
}

#[derive(Deserialize)]
struct RestBranch {
    #[serde(rename = "ref")]
    ref_name: String,
    sha: String,
    repo: Option<RestRepository>,
}

#[derive(Deserialize)]
struct RestRepository {
    name: String,
    owner: OwnerNode,
}

impl RestPullRequest {
    fn into_pull_request(self, repository: &GitHubRepository) -> PullRequest {
        PullRequest {
            key: PullRequestKey {
                repository: repository.clone(),
                number: self.number,
            },
            title: self.title.into(),
            body: self.body.unwrap_or_default().into(),
            url: self.html_url.into(),
            state: if self.draft {
                PullRequestState::Draft
            } else {
                PullRequestState::Open
            },
            checks: None,
            review_decision: None,
            mergeability: Mergeability::Unknown,
            unresolved_review_conversations: 0,
            head_ref_name: self.head.ref_name.into(),
            head_sha: self.head.sha.into(),
            head_repository: self.head.repo.map(|head| {
                GitHubRepository::new(repository.host.clone(), head.owner.login, head.name)
            }),
            closed_at: None,
        }
    }
}

#[derive(Deserialize)]
struct RestError {
    #[serde(default)]
    message: String,
    #[serde(default)]
    errors: Vec<RestErrorDetail>,
}

/// One validation error. GitHub sends either a message, or a field and a code.
#[derive(Deserialize)]
struct RestErrorDetail {
    message: Option<String>,
    field: Option<String>,
    code: Option<String>,
}

impl RestErrorDetail {
    fn message(&self) -> Option<String> {
        if let Some(message) = &self.message {
            return Some(message.clone());
        }
        match (self.field.as_deref(), self.code.as_deref()) {
            (Some(field), Some("invalid")) => Some(format!("The {field} is invalid.")),
            (Some(field), Some("missing_field")) => Some(format!("The {field} is missing.")),
            (Some(field), Some(code)) => Some(format!("The {field} is {code}.")),
            _ => None,
        }
    }
}

#[derive(Deserialize)]
struct PullRequestByNumberData {
    repository: Option<PullRequestRepositoryNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequestRepositoryNode {
    pull_request: Option<PullRequestNode>,
}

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
struct BranchPullRequestsData {
    repository: Option<RepositoryNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RepositoryNode {
    default_branch_ref: Option<RefNode>,
    pull_requests: PullRequestConnection,
    parent: Option<ParentNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ParentNode {
    name: String,
    owner: OwnerNode,
    pull_requests: PullRequestConnection,
}

#[derive(Deserialize)]
struct RefNode {
    name: String,
}

#[derive(Deserialize)]
struct OwnerNode {
    login: String,
}

#[derive(Deserialize)]
struct RepositoryRefNode {
    name: String,
    owner: OwnerNode,
}

#[derive(Deserialize)]
struct PullRequestConnection {
    nodes: Vec<Option<PullRequestNode>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequestNode {
    number: u64,
    title: String,
    #[serde(default)]
    body: String,
    url: String,
    state: PullRequestStateNode,
    is_draft: bool,
    closed_at: Option<String>,
    head_ref_name: String,
    head_ref_oid: String,
    head_repository: Option<RepositoryRefNode>,
    review_decision: Option<ReviewDecisionNode>,
    mergeable: MergeableNode,
    review_threads: ReviewThreadConnection,
    commits: CommitConnection,
}

#[derive(Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum PullRequestStateNode {
    Open,
    Closed,
    Merged,
}

#[derive(Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum ReviewDecisionNode {
    Approved,
    ChangesRequested,
    ReviewRequired,
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum MergeableNode {
    Mergeable,
    Conflicting,
    #[serde(other)]
    Unknown,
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
    state: StatusStateNode,
}

#[derive(Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum StatusStateNode {
    Success,
    Failure,
    Error,
    Pending,
    Expected,
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
struct Comparison {
    status: String,
}

impl PullRequestNode {
    /// The pull request, and the cursor of its next page of Review
    /// Conversations when it has more than the first page.
    fn into_pull_request(self, repository: &GitHubRepository) -> (PullRequest, Option<String>) {
        let state = match self.state {
            PullRequestStateNode::Open if self.is_draft => PullRequestState::Draft,
            PullRequestStateNode::Open => PullRequestState::Open,
            PullRequestStateNode::Closed => PullRequestState::Closed,
            PullRequestStateNode::Merged => PullRequestState::Merged,
        };
        let checks = self
            .commits
            .nodes
            .into_iter()
            .flatten()
            .next()
            .and_then(|node| node.commit.status_check_rollup)
            .and_then(|rollup| match rollup.state {
                StatusStateNode::Success => Some(ChecksStatus::Passing),
                StatusStateNode::Failure | StatusStateNode::Error => Some(ChecksStatus::Failing),
                StatusStateNode::Pending | StatusStateNode::Expected => Some(ChecksStatus::Pending),
                StatusStateNode::Unknown => None,
            });
        let next_review_threads_page = self.review_threads.next_page();
        let pull_request = PullRequest {
            key: PullRequestKey {
                repository: repository.clone(),
                number: self.number,
            },
            title: self.title.into(),
            body: self.body.into(),
            url: self.url.into(),
            state,
            checks,
            review_decision: self.review_decision.and_then(|decision| match decision {
                ReviewDecisionNode::Approved => Some(ReviewDecision::Approved),
                ReviewDecisionNode::ChangesRequested => Some(ReviewDecision::ChangesRequested),
                ReviewDecisionNode::ReviewRequired => Some(ReviewDecision::ReviewRequired),
                ReviewDecisionNode::Unknown => None,
            }),
            mergeability: match self.mergeable {
                MergeableNode::Mergeable => Mergeability::Mergeable,
                MergeableNode::Conflicting => Mergeability::Conflicting,
                MergeableNode::Unknown => Mergeability::Unknown,
            },
            unresolved_review_conversations: self.review_threads.unresolved_count(),
            head_ref_name: self.head_ref_name.into(),
            head_sha: self.head_ref_oid.into(),
            head_repository: self.head_repository.map(|head| {
                GitHubRepository::new(repository.host.clone(), head.owner.login, head.name)
            }),
            closed_at: self.closed_at.and_then(|closed_at| {
                DateTime::parse_from_rfc3339(&closed_at)
                    .map(|closed_at| closed_at.with_timezone(&Utc))
                    .log_err()
            }),
        };
        (pull_request, next_review_threads_page)
    }
}

const REVIEW_CONVERSATIONS_QUERY: &str = "
query PullRequestReviewConversations($owner: String!, $name: String!, $number: Int!, $after: String) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      reviewThreads(first: 100, after: $after) {
        pageInfo { hasNextPage endCursor }
        nodes { ...ReviewConversationFields }
      }
    }
  }
}
";

const REVIEW_CONVERSATION_FIELDS_FRAGMENT: &str = "
fragment ReviewConversationFields on PullRequestReviewThread {
  id
  isResolved
  isOutdated
  path
  line
  startLine
  originalLine
  originalStartLine
  diffSide
  resolvedBy { login }
  viewerCanReply
  viewerCanResolve
  viewerCanUnresolve
  comments(first: 100) {
    pageInfo { hasNextPage endCursor }
    nodes { id author { login } body createdAt publishedAt url diffHunk }
  }
}
";

const CONVERSATION_COMMENTS_QUERY: &str = "
query ReviewConversationComments($id: ID!, $after: String!) {
  node(id: $id) {
    ... on PullRequestReviewThread {
      comments(first: 100, after: $after) {
        pageInfo { hasNextPage endCursor }
        nodes { id author { login } body createdAt publishedAt url diffHunk }
      }
    }
  }
}
";

const PR_COMMENTS_QUERY: &str = "
query PullRequestComments($owner: String!, $name: String!, $number: Int!, $after: String) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      comments(first: 100, after: $after) {
        pageInfo { hasNextPage endCursor }
        nodes { id author { login } body createdAt publishedAt url }
      }
    }
  }
}
";

fn parse_time(time: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(time)
        .map(|time| time.with_timezone(&Utc))
        .log_err()
}

const VIEWER_QUERY: &str = "
query Viewer {
  viewer { login }
}
";

#[derive(Deserialize)]
struct ViewerData {
    viewer: OwnerNode,
}

const ADD_REPLY_MUTATION: &str = "
mutation AddReviewConversationReply($threadId: ID!, $body: String!) {
  addPullRequestReviewThreadReply(input: {pullRequestReviewThreadId: $threadId, body: $body}) {
    comment { id }
  }
}
";

const RESOLVE_MUTATION: &str = "
mutation ResolveReviewConversation($threadId: ID!) {
  resolveReviewThread(input: {threadId: $threadId}) { thread { id isResolved } }
}
";

const UNRESOLVE_MUTATION: &str = "
mutation UnresolveReviewConversation($threadId: ID!) {
  unresolveReviewThread(input: {threadId: $threadId}) { thread { id isResolved } }
}
";

#[derive(Deserialize)]
struct DiscussionData<T> {
    repository: Option<DiscussionRepositoryNode<T>>,
}

impl<T> DiscussionData<T> {
    fn into_page(self) -> Option<T> {
        self.repository?.pull_request
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiscussionRepositoryNode<T> {
    pull_request: Option<T>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewConversationsPage {
    review_threads: Connection<ReviewConversationNode>,
}

#[derive(Deserialize)]
struct PrCommentsPage {
    comments: Connection<CommentNode>,
}

#[derive(Deserialize)]
struct ConversationCommentsData {
    node: Option<ConversationCommentsNode>,
}

#[derive(Deserialize)]
struct ConversationCommentsNode {
    comments: Connection<CommentNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Connection<T> {
    page_info: PageInfo,
    nodes: Vec<Option<T>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewConversationNode {
    id: String,
    is_resolved: bool,
    is_outdated: bool,
    path: String,
    line: Option<u32>,
    start_line: Option<u32>,
    original_line: Option<u32>,
    original_start_line: Option<u32>,
    diff_side: Option<String>,
    resolved_by: Option<OwnerNode>,
    viewer_can_reply: bool,
    viewer_can_resolve: bool,
    viewer_can_unresolve: bool,
    comments: Connection<CommentNode>,
}

impl ReviewConversationNode {
    fn into_review_conversation(self) -> ReviewConversation {
        // Outdated ones have no current line, so they show where they were left.
        let (line, start_line) = match self.line {
            Some(line) => (Some(line), self.start_line),
            None => (self.original_line, self.original_start_line),
        };
        let lines = line.map(|end| start_line.filter(|start| *start <= end).unwrap_or(end)..=end);
        let comments = self
            .comments
            .nodes
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        let diff_hunk = comments
            .first()
            .and_then(|comment| comment.diff_hunk.clone())
            .unwrap_or_default();
        ReviewConversation {
            id: self.id.into(),
            path: self.path.into(),
            lines,
            on_old_side: self.diff_side.as_deref() == Some("LEFT"),
            is_resolved: self.is_resolved,
            is_outdated: self.is_outdated,
            resolved_by: self.resolved_by.map(|login| login.login.into()),
            can_reply: self.viewer_can_reply,
            can_resolve: self.viewer_can_resolve,
            can_unresolve: self.viewer_can_unresolve,
            diff_hunk: diff_hunk.into(),
            comments: comments
                .into_iter()
                .map(CommentNode::into_comment)
                .collect(),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CommentNode {
    id: String,
    author: Option<OwnerNode>,
    #[serde(default)]
    body: String,
    created_at: Option<String>,
    published_at: Option<String>,
    #[serde(default)]
    url: String,
    diff_hunk: Option<String>,
}

impl CommentNode {
    fn into_comment(self) -> Comment {
        Comment {
            id: self.id.into(),
            author: self
                .author
                .map_or_else(|| "ghost".into(), |author| author.login.into()),
            body: self.body.into(),
            created_at: self.created_at.as_deref().and_then(parse_time),
            published_at: self.published_at.as_deref().and_then(parse_time),
            url: self.url.into(),
        }
    }
}
