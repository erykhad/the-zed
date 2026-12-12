//! Fakes for everything the GitHub integration reads from outside Zed: the
//! GitHub API, `gh`, environment variables and the keychain.

use std::collections::VecDeque;
use std::sync::Arc;

use anyhow::Result;
use collections::{HashMap, HashSet};
use credentials_provider::test_support::FakeCredentialsProvider;
use futures::{AsyncReadExt as _, FutureExt as _, future::BoxFuture};
use http_client::{AsyncBody, FakeHttpClient, HttpClient, Request, Response, Url};
use parking_lot::Mutex;
use serde_json::{Value, json};

use crate::{GhCli, GitHubDependencies, token_credentials_url};

/// Every external dependency, faked. Nothing is set up: no token, no
/// repositories on GitHub.
pub struct FakeGitHubDependencies {
    pub github: FakeGitHub,
    pub gh: Arc<FakeGh>,
    pub env: FakeEnvironment,
    pub credentials: Arc<FakeCredentialsProvider>,
}

impl FakeGitHubDependencies {
    pub fn new() -> Self {
        Self {
            github: FakeGitHub::new(),
            gh: Arc::new(FakeGh::default()),
            env: FakeEnvironment::default(),
            credentials: Arc::new(FakeCredentialsProvider::default()),
        }
    }

    pub fn dependencies(&self) -> GitHubDependencies {
        self.dependencies_with_http_client(self.github.http_client())
    }

    pub fn dependencies_with_http_client(
        &self,
        http_client: Arc<dyn HttpClient>,
    ) -> GitHubDependencies {
        GitHubDependencies {
            http_client,
            credentials_provider: self.credentials.clone(),
            env_var: self.env.env_var(),
            gh: self.gh.clone(),
        }
    }

    /// Saves a token in the fake keychain, as signing in from Zed does.
    pub fn save_token(&self, host: &str, token: &str) {
        self.credentials
            .state
            .lock()
            .keys
            .insert(token_credentials_url(host), token.as_bytes().to_vec());
    }
}

#[derive(Clone, Default)]
pub struct FakeEnvironment(Arc<Mutex<HashMap<String, String>>>);

impl FakeEnvironment {
    pub fn set(&self, name: &str, value: &str) {
        self.0.lock().insert(name.to_string(), value.to_string());
    }

    pub fn remove(&self, name: &str) {
        self.0.lock().remove(name);
    }

    fn env_var(&self) -> Arc<dyn Fn(&str) -> Option<String> + Send + Sync> {
        let variables = self.0.clone();
        Arc::new(move |name| variables.lock().get(name).cloned())
    }
}

#[derive(Default)]
pub struct FakeGh {
    state: Mutex<FakeGhState>,
}

#[derive(Default)]
struct FakeGhState {
    tokens: HashMap<String, String>,
    hangs: bool,
    calls: Vec<String>,
}

impl FakeGh {
    /// Signs `gh` in to `host`.
    pub fn set_token(&self, host: &str, token: &str) {
        self.state
            .lock()
            .tokens
            .insert(host.to_string(), token.to_string());
    }

    /// Makes every `gh auth token` call hang.
    pub fn hang(&self) {
        self.state.lock().hangs = true;
    }

    /// The hosts `gh auth token --hostname` ran for, in order.
    pub fn calls(&self) -> Vec<String> {
        self.state.lock().calls.clone()
    }
}

impl GhCli for FakeGh {
    fn auth_token(&self, host: &str) -> BoxFuture<'static, Result<Option<String>>> {
        let mut state = self.state.lock();
        state.calls.push(host.to_string());
        if state.hangs {
            return futures::future::pending().boxed();
        }
        futures::future::ready(Ok(state.tokens.get(host).cloned())).boxed()
    }
}

/// A request the fake GitHub API received.
#[derive(Clone, Debug, PartialEq)]
pub struct FakeRequest {
    pub method: String,
    pub url: String,
    pub authorization: Option<String>,
    /// The GraphQL operation name, such as `PullRequestByNumber`, for GraphQL requests.
    pub operation: Option<String>,
    /// The GraphQL variables, for GraphQL requests.
    pub variables: Option<Value>,
    /// The JSON body, for REST requests that send one.
    pub body: Option<Value>,
}

#[derive(Clone, Debug)]
pub struct FakeRepository {
    pub default_branch: String,
    /// The `(owner, name)` of the repository this one is a fork of.
    pub parent: Option<(String, String)>,
}

#[derive(Clone, Debug)]
pub struct FakePullRequest {
    pub number: u64,
    pub title: String,
    pub body: String,
    /// `OPEN`, `CLOSED` or `MERGED`.
    pub state: &'static str,
    pub is_draft: bool,
    pub head_owner: String,
    pub head_repository: String,
    pub head_ref_name: String,
    pub head_sha: String,
    /// `APPROVED`, `CHANGES_REQUESTED`, `REVIEW_REQUIRED` or `None`.
    pub review_decision: Option<&'static str>,
    /// `MERGEABLE`, `CONFLICTING` or `UNKNOWN`.
    pub mergeable: &'static str,
    /// The check rollup state, such as `SUCCESS`, `FAILURE` or `PENDING`.
    pub checks: Option<&'static str>,
    /// When it was merged or closed, in RFC 3339.
    pub closed_at: Option<String>,
    pub review_conversations: Vec<FakeReviewConversation>,
    /// GitHub's `mergeStateStatus`, such as `CLEAN`, `BLOCKED` or `BEHIND`.
    pub merge_state_status: &'static str,
    /// The method of the enabled auto-merge, such as `SQUASH`.
    pub auto_merge_method: Option<&'static str>,
    pub viewer_can_enable_auto_merge: bool,
    pub pr_comments: Vec<FakeComment>,
    /// The check runs and commit statuses on the head commit, in GitHub's order.
    pub check_contexts: Vec<FakeCheck>,
}

/// A check on a pull request's head commit.
#[derive(Clone, Debug)]
pub enum FakeCheck {
    /// A GitHub Actions job of a workflow run for the `pull_request` event,
    /// in the pull request's base repository.
    ActionsJob {
        id: u64,
        workflow: String,
        name: String,
        /// Such as `COMPLETED` or `IN_PROGRESS`.
        status: &'static str,
        /// Such as `SUCCESS`, `FAILURE` or `CANCELLED`.
        conclusion: Option<&'static str>,
    },
    /// A check run of another GitHub App.
    CheckRun {
        app: String,
        name: String,
        status: &'static str,
        conclusion: Option<&'static str>,
        url: String,
    },
    /// A commit status.
    Status {
        context: String,
        /// Such as `SUCCESS`, `FAILURE`, `ERROR` or `PENDING`.
        state: &'static str,
        url: Option<String>,
    },
}

impl FakeCheck {
    /// A completed GitHub Actions job with `conclusion`.
    pub fn actions_job(id: u64, workflow: &str, name: &str, conclusion: &'static str) -> Self {
        Self::ActionsJob {
            id,
            workflow: workflow.to_string(),
            name: name.to_string(),
            status: "COMPLETED",
            conclusion: Some(conclusion),
        }
    }

    pub fn status(context: &str, state: &'static str, url: &str) -> Self {
        Self::Status {
            context: context.to_string(),
            state,
            url: Some(url.to_string()),
        }
    }
}

/// What a repository allows when merging.
#[derive(Clone, Debug)]
pub struct FakeMergeSettings {
    pub merge_commit_allowed: bool,
    pub squash_merge_allowed: bool,
    pub rebase_merge_allowed: bool,
    pub delete_branch_on_merge: bool,
}

impl Default for FakeMergeSettings {
    fn default() -> Self {
        Self {
            merge_commit_allowed: true,
            squash_merge_allowed: true,
            rebase_merge_allowed: true,
            delete_branch_on_merge: false,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct FakeReviewConversation {
    /// The node ID. Empty means `<number>-<index>`, from the pull request and its position.
    pub id: String,
    pub is_resolved: bool,
    pub is_outdated: bool,
    pub path: String,
    pub line: Option<u32>,
    pub start_line: Option<u32>,
    pub original_line: Option<u32>,
    pub original_start_line: Option<u32>,
    pub resolved_by: Option<String>,
    /// Whether the signed-in user can't reply, resolve or unresolve.
    pub read_only: bool,
    pub comments: Vec<FakeComment>,
}

impl FakeReviewConversation {
    pub fn unresolved() -> Self {
        Self::default()
    }

    pub fn resolved() -> Self {
        Self {
            is_resolved: true,
            ..Self::default()
        }
    }

    /// An unresolved Review Conversation on `line` of `path`.
    pub fn on(id: &str, path: &str, line: u32) -> Self {
        Self {
            id: id.to_string(),
            path: path.to_string(),
            line: Some(line),
            original_line: Some(line),
            ..Self::default()
        }
    }

    pub fn with_comment(mut self, author: &str, body: &str) -> Self {
        let index = self.comments.len();
        self.comments.push(FakeComment {
            id: format!("{}-comment-{index}", self.id),
            author: Some(author.to_string()),
            body: body.to_string(),
            created_at: format!("2026-01-01T00:{:02}:00Z", index % 60),
            published_at: None,
            diff_hunk: format!("@@ -1,1 +1,1 @@ {}", self.path),
        });
        self
    }
}

#[derive(Clone, Debug, Default)]
pub struct FakeComment {
    pub id: String,
    /// `None` for a deleted account.
    pub author: Option<String>,
    pub body: String,
    /// In RFC 3339.
    pub created_at: String,
    /// In RFC 3339. `None` means the same as `created_at`.
    pub published_at: Option<String>,
    /// The diff hunk a review comment was left on. Unused for PR Comments.
    pub diff_hunk: String,
}

impl FakeComment {
    pub fn new(id: &str, author: &str, body: &str) -> Self {
        Self {
            id: id.to_string(),
            author: Some(author.to_string()),
            body: body.to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            published_at: None,
            diff_hunk: String::new(),
        }
    }
}

/// How many Review Conversations the fake returns per page, as GitHub does for `first: 100`.
const REVIEW_CONVERSATION_PAGE_SIZE: usize = 100;

impl FakePullRequest {
    /// An open pull request from `head_owner/head_repository:head_ref_name`.
    pub fn open(
        number: u64,
        head_owner: &str,
        head_repository: &str,
        head_ref_name: &str,
        head_sha: &str,
    ) -> Self {
        Self {
            number,
            title: format!("Pull request {number}"),
            body: String::new(),
            state: "OPEN",
            is_draft: false,
            head_owner: head_owner.to_string(),
            head_repository: head_repository.to_string(),
            head_ref_name: head_ref_name.to_string(),
            head_sha: head_sha.to_string(),
            review_decision: None,
            mergeable: "MERGEABLE",
            checks: None,
            closed_at: None,
            review_conversations: Vec::new(),
            merge_state_status: "CLEAN",
            auto_merge_method: None,
            viewer_can_enable_auto_merge: true,
            pr_comments: Vec::new(),
            check_contexts: Vec::new(),
        }
    }

    pub fn with_state(mut self, state: &'static str) -> Self {
        self.state = state;
        self
    }

    /// Sets when it was merged or closed, such as `2026-01-01T00:00:00Z`.
    pub fn with_closed_at(mut self, closed_at: &str) -> Self {
        self.closed_at = Some(closed_at.to_string());
        self
    }
}

#[derive(Default)]
struct FakeGitHubState {
    repositories: HashMap<(String, String, String), FakeRepository>,
    /// Branches besides the default branch, with the time of their last
    /// commit in RFC 3339, by the `(host, owner, name)` of their repository.
    branches: HashMap<(String, String, String), Vec<(String, String)>>,
    /// Pull requests by the `(host, owner, name)` of their base repository.
    pull_requests: HashMap<(String, String, String), Vec<FakePullRequest>>,
    comparisons: HashMap<(String, String, String, String, String), String>,
    rate_limits: VecDeque<u64>,
    requests: Vec<FakeRequest>,
    /// The login of the token's user, who writes replies.
    viewer_login: String,
    /// Repositories where creating a pull request is forbidden.
    read_only: HashSet<(String, String, String)>,
    merge_settings: HashMap<(String, String, String), FakeMergeSettings>,
    /// Repositories where merging and deleting branches is forbidden.
    merges_forbidden: HashSet<(String, String, String)>,
    /// `owner/name:branch` of each branch deleted through the API.
    deleted_branches: Vec<String>,
    /// Whether every request fails with a server error.
    unavailable: bool,
    /// GitHub Actions job logs by `(host, owner, name, job id)`.
    job_logs: HashMap<(String, String, String, u64), String>,
}

/// An in-memory GitHub API for the queries the integration sends.
#[derive(Clone, Default)]
pub struct FakeGitHub {
    state: Arc<Mutex<FakeGitHubState>>,
}

fn repository_key(host: &str, owner: &str, name: &str) -> (String, String, String) {
    (
        host.to_lowercase(),
        owner.to_lowercase(),
        name.to_lowercase(),
    )
}

impl FakeGitHub {
    pub fn new() -> Self {
        let github = Self::default();
        github.state.lock().viewer_login = "me".to_string();
        github
    }

    pub fn http_client(&self) -> Arc<dyn HttpClient> {
        let state = self.state.clone();
        FakeHttpClient::create(move |request| {
            let state = state.clone();
            async move { handle_request(&state, request).await }
        })
    }

    pub fn add_repository(&self, host: &str, owner: &str, name: &str, repository: FakeRepository) {
        self.state
            .lock()
            .repositories
            .insert(repository_key(host, owner, name), repository);
    }

    /// Adds a branch to `owner/name` whose last commit is at `committed_at`
    /// (RFC 3339). The default branch counts as the oldest unless it's added
    /// with a time too.
    pub fn add_branch(
        &self,
        host: &str,
        owner: &str,
        name: &str,
        branch: &str,
        committed_at: &str,
    ) {
        self.state
            .lock()
            .branches
            .entry(repository_key(host, owner, name))
            .or_default()
            .push((branch.to_string(), committed_at.to_string()));
    }

    /// Adds a pull request into `owner/name`. Later ones count as newer.
    pub fn add_pull_request(
        &self,
        host: &str,
        owner: &str,
        name: &str,
        pull_request: FakePullRequest,
    ) {
        self.state
            .lock()
            .pull_requests
            .entry(repository_key(host, owner, name))
            .or_default()
            .push(pull_request);
    }

    /// Changes a pull request in `owner/name`.
    pub fn update_pull_request(
        &self,
        host: &str,
        owner: &str,
        name: &str,
        number: u64,
        update: impl FnOnce(&mut FakePullRequest),
    ) {
        if let Some(pull_request) = self
            .state
            .lock()
            .pull_requests
            .get_mut(&repository_key(host, owner, name))
            .and_then(|pull_requests| {
                pull_requests
                    .iter_mut()
                    .find(|pull_request| pull_request.number == number)
            })
        {
            update(pull_request);
        }
    }

    /// Changes a pull request's state, such as to `MERGED`.
    pub fn set_pull_request_state(
        &self,
        host: &str,
        owner: &str,
        name: &str,
        number: u64,
        state: &'static str,
    ) {
        if let Some(pull_request) = self
            .state
            .lock()
            .pull_requests
            .get_mut(&repository_key(host, owner, name))
            .and_then(|pull_requests| {
                pull_requests
                    .iter_mut()
                    .find(|pull_request| pull_request.number == number)
            })
        {
            pull_request.state = state;
        }
    }

    /// Merges or closes a pull request (`state` is `MERGED` or `CLOSED`) at
    /// `closed_at`, in RFC 3339.
    pub fn finish_pull_request(
        &self,
        host: &str,
        owner: &str,
        name: &str,
        number: u64,
        state: &'static str,
        closed_at: &str,
    ) {
        self.set_pull_request_state(host, owner, name, number, state);
        if let Some(pull_request) = self
            .state
            .lock()
            .pull_requests
            .get_mut(&repository_key(host, owner, name))
            .and_then(|pull_requests| {
                pull_requests
                    .iter_mut()
                    .find(|pull_request| pull_request.number == number)
            })
        {
            pull_request.closed_at = Some(closed_at.to_string());
        }
    }

    /// Sets the `status` (`identical`, `behind`, `ahead` or `diverged`) that
    /// comparing `base...head` in `owner/name` returns. Unset comparisons are 404s.
    pub fn set_comparison(
        &self,
        host: &str,
        owner: &str,
        name: &str,
        base: &str,
        head: &str,
        status: &str,
    ) {
        let (host, owner, name) = repository_key(host, owner, name);
        self.state.lock().comparisons.insert(
            (host, owner, name, base.to_string(), head.to_string()),
            status.to_string(),
        );
    }

    /// Makes creating pull requests in `owner/name` fail as it does for a
    /// token without write access.
    pub fn make_read_only(&self, host: &str, owner: &str, name: &str) {
        self.state
            .lock()
            .read_only
            .insert(repository_key(host, owner, name));
    }

    /// Sets which merge methods `owner/name` allows. All are allowed by default.
    pub fn set_merge_settings(
        &self,
        host: &str,
        owner: &str,
        name: &str,
        settings: FakeMergeSettings,
    ) {
        self.state
            .lock()
            .merge_settings
            .insert(repository_key(host, owner, name), settings);
    }

    /// Makes merging, auto-merge and deleting branches in `owner/name` fail
    /// as they do for a token without write access.
    pub fn forbid_merges(&self, host: &str, owner: &str, name: &str) {
        self.state
            .lock()
            .merges_forbidden
            .insert(repository_key(host, owner, name));
    }

    /// The branches deleted through the API, as `owner/name:branch`.
    pub fn deleted_branches(&self) -> Vec<String> {
        self.state.lock().deleted_branches.clone()
    }

    /// Sets the log of a GitHub Actions job. Jobs without one answer 404, as
    /// GitHub does for expired logs.
    pub fn set_job_log(&self, host: &str, owner: &str, name: &str, job_id: u64, log: &str) {
        let (host, owner, name) = repository_key(host, owner, name);
        self.state
            .lock()
            .job_logs
            .insert((host, owner, name, job_id), log.to_string());
    }

    /// Makes the next request fail with a rate limit that asks to retry after `seconds`.
    pub fn rate_limit_next_request(&self, seconds: u64) {
        self.state.lock().rate_limits.push_back(seconds);
    }

    /// Makes every request fail with a server error until set back.
    pub fn set_unavailable(&self, unavailable: bool) {
        self.state.lock().unavailable = unavailable;
    }

    pub fn requests(&self) -> Vec<FakeRequest> {
        self.state.lock().requests.clone()
    }

    pub fn take_requests(&self) -> Vec<FakeRequest> {
        std::mem::take(&mut self.state.lock().requests)
    }

    /// The GraphQL operations received so far, in order, such as `PullRequestByNumber`.
    pub fn operations(&self) -> Vec<String> {
        self.state
            .lock()
            .requests
            .iter()
            .filter_map(|request| request.operation.clone())
            .collect()
    }

    /// The Review Conversation with node ID `id`, on any pull request.
    pub fn review_conversation(&self, id: &str) -> Option<FakeReviewConversation> {
        let state = self.state.lock();
        state.pull_requests.values().flatten().find_map(|pull_request| {
            pull_request
                .review_conversations
                .iter()
                .enumerate()
                .find(|(index, conversation)| {
                    review_conversation_id(pull_request, *index, conversation) == id
                })
                .map(|(_, conversation)| conversation.clone())
        })
    }
}

fn review_conversation_id(
    pull_request: &FakePullRequest,
    index: usize,
    conversation: &FakeReviewConversation,
) -> String {
    if conversation.id.is_empty() {
        format!("{}-{index}", pull_request.number)
    } else {
        conversation.id.clone()
    }
}

async fn handle_request(
    state: &Arc<Mutex<FakeGitHubState>>,
    request: Request<AsyncBody>,
) -> Result<Response<AsyncBody>> {
    let method = request.method().to_string();
    let url = request.uri().to_string();
    let authorization = request
        .headers()
        .get("Authorization")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let mut body = Vec::new();
    request.into_body().read_to_end(&mut body).await?;
    let body = serde_json::from_slice::<Value>(&body).ok();
    let variables = body
        .as_ref()
        .and_then(|body| body.get("variables").cloned());

    let query = body
        .as_ref()
        .and_then(|body| body.get("query"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let operation = query
        .split_whitespace()
        .skip_while(|word| *word != "query" && *word != "mutation")
        .nth(1)
        .map(|name| name.split('(').next().unwrap_or(name).to_string());

    let mut state = state.lock();
    state.requests.push(FakeRequest {
        method: method.clone(),
        url: url.clone(),
        authorization,
        operation,
        variables: variables.clone(),
        body: body.clone().filter(|_| variables.is_none()),
    });

    if let Some(seconds) = state.rate_limits.pop_front() {
        return Ok(Response::builder()
            .status(403)
            .header("retry-after", seconds.to_string())
            .header("x-ratelimit-remaining", "0")
            .body(AsyncBody::from(
                r#"{"message":"API rate limit exceeded"}"#.to_string(),
            ))?);
    }

    if state.unavailable {
        return json_response(502, json!({ "message": "Server Error" }));
    }

    let parsed = Url::parse(&url)?;
    let url_host = parsed.host_str().unwrap_or_default().to_string();
    let path = parsed.path().to_string();
    let (host, endpoint) = if let Some(endpoint) = path.strip_prefix("/api/v3/") {
        (url_host, endpoint.to_string())
    } else if path == "/api/graphql" {
        (url_host, "graphql".to_string())
    } else {
        let host = url_host
            .strip_prefix("api.")
            .unwrap_or(&url_host)
            .to_string();
        (host, path.trim_start_matches('/').to_string())
    };

    if endpoint == "graphql" && method == "POST" {
        if let Some(response) = handle_discussion_request(&mut state, &host, &query, variables.clone())
        {
            return json_response(200, response);
        }
        if query.contains("query Viewer") {
            return json_response(
                200,
                json!({ "data": { "viewer": { "login": state.viewer_login } } }),
            );
        }
        if query.contains("query BranchPullRequests(") {
            let variables = variables.unwrap_or_default();
            let variable = |name: &str| {
                variables
                    .get(name)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            };
            let response = branch_pull_requests(
                &state,
                &host,
                &variable("owner"),
                &variable("name"),
                &variable("head"),
            );
            return json_response(200, response);
        }
        if query.contains("query BatchedBranchPullRequests(") {
            let variables = variables.unwrap_or_default();
            let variable = |name: String| {
                variables
                    .get(&name)
                    .and_then(Value::as_str)
                    .map(str::to_string)
            };
            let mut data = serde_json::Map::new();
            let mut errors = Vec::new();
            let mut index = 0;
            while let Some(owner) = variable(format!("owner{index}")) {
                let name = variable(format!("name{index}")).unwrap_or_default();
                let head = variable(format!("head{index}")).unwrap_or_default();
                let mut response = branch_pull_requests(&state, &host, &owner, &name, &head);
                data.insert(
                    format!("b{index}"),
                    response["data"]["repository"].take(),
                );
                if let Some(Value::Array(response_errors)) = response.get_mut("errors") {
                    errors.append(response_errors);
                }
                index += 1;
            }
            let mut response = json!({ "data": data });
            if !errors.is_empty() {
                response["errors"] = Value::Array(errors);
            }
            return json_response(200, response);
        }
        if query.contains("query PullRequestByNumber(") {
            let variables = variables.unwrap_or_default();
            let variable = |name: &str| {
                variables
                    .get(name)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            };
            let number = variables
                .get("number")
                .and_then(Value::as_u64)
                .unwrap_or_default();
            let response = pull_request_by_number(
                &state,
                &host,
                &variable("owner"),
                &variable("name"),
                number,
            );
            return json_response(200, response);
        }
        if query.contains("query BatchedPullRequestsByNumber(") {
            let variables = variables.unwrap_or_default();
            let mut data = serde_json::Map::new();
            let mut errors = Vec::new();
            let mut index = 0;
            while let Some(owner) = variables
                .get(format!("owner{index}"))
                .and_then(Value::as_str)
            {
                let name = variables
                    .get(format!("name{index}"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let number = variables
                    .get(format!("number{index}"))
                    .and_then(Value::as_u64)
                    .unwrap_or_default();
                let mut response = pull_request_by_number(&state, &host, owner, name, number);
                data.insert(format!("p{index}"), response["data"]["repository"].take());
                if let Some(Value::Array(response_errors)) = response.get_mut("errors") {
                    errors.append(response_errors);
                }
                index += 1;
            }
            let mut response = json!({ "data": data });
            if !errors.is_empty() {
                response["errors"] = Value::Array(errors);
            }
            return json_response(200, response);
        }
        if query.contains("query RepositoryWithParent(") {
            let variables = variables.unwrap_or_default();
            let variable = |name: &str| {
                variables
                    .get(name)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            };
            let response =
                repository_with_parent(&state, &host, &variable("owner"), &variable("name"));
            return json_response(200, response);
        }
        if query.contains("query OpenPullRequests(") {
            let variables = variables.unwrap_or_default();
            let variable = |name: &str| {
                variables
                    .get(name)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            };
            let response = open_pull_requests(&state, &host, &variable("owner"), &variable("name"));
            return json_response(200, response);
        }
        if query.contains("query PullRequestReviewThreads(") {
            let variables = variables.unwrap_or_default();
            let variable = |name: &str| {
                variables
                    .get(name)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            };
            let number = variables
                .get("number")
                .and_then(Value::as_u64)
                .unwrap_or_default();
            let pull_request = state
                .pull_requests
                .get(&repository_key(
                    &host,
                    &variable("owner"),
                    &variable("name"),
                ))
                .and_then(|pull_requests| {
                    pull_requests
                        .iter()
                        .find(|pull_request| pull_request.number == number)
                });
            let response = match pull_request {
                Some(pull_request) => json!({
                    "data": { "repository": { "pullRequest": {
                        "reviewThreads": review_threads_page(pull_request, Some(&variable("after"))),
                    } } }
                }),
                None => json!({ "data": { "repository": { "pullRequest": null } } }),
            };
            return json_response(200, response);
        }
        if query.contains("query PullRequestChecks(") {
            let variables = variables.unwrap_or_default();
            return json_response(200, pull_request_checks(&state, &host, &variables));
        }
        if query.contains("query PullRequestMergeOptions(") {
            let variables = variables.unwrap_or_default();
            return json_response(200, merge_options(&state, &host, &variables));
        }
        if query.contains("mutation EnablePullRequestAutoMerge(")
            || query.contains("mutation DisablePullRequestAutoMerge(")
        {
            let variables = variables.unwrap_or_default();
            let enable = query.contains("mutation EnablePullRequestAutoMerge(");
            return json_response(200, set_auto_merge(&mut state, &variables, enable));
        }
        return json_response(200, json!({ "errors": [{ "message": "unknown query" }] }));
    }

    if method == "PUT"
        && let Some(rest) = endpoint.strip_prefix("repos/")
        && let [owner, name, "pulls", number, "merge"] = rest.split('/').collect::<Vec<_>>()[..]
    {
        let number = number.parse::<u64>().unwrap_or_default();
        return merge_pull_request(
            &mut state,
            &host,
            owner,
            name,
            number,
            body.unwrap_or_default(),
        );
    }

    if method == "DELETE"
        && let Some(rest) = endpoint.strip_prefix("repos/")
        && let [owner, name, "git", "refs", "heads", branch] =
            rest.splitn(6, '/').collect::<Vec<_>>()[..]
    {
        let key = repository_key(&host, owner, name);
        if !state.repositories.contains_key(&key) {
            return json_response(404, json!({ "message": "Not Found" }));
        }
        if state.merges_forbidden.contains(&key) {
            return json_response(
                403,
                json!({ "message": "Resource not accessible by personal access token" }),
            );
        }
        state
            .deleted_branches
            .push(format!("{owner}/{name}:{branch}"));
        return Ok(Response::builder().status(204).body(AsyncBody::empty())?);
    }

    if method == "POST"
        && let Some(rest) = endpoint.strip_prefix("repos/")
        && let [owner, name, "pulls"] = rest.split('/').collect::<Vec<_>>()[..]
    {
        return create_pull_request(&mut state, &host, owner, name, body.unwrap_or_default());
    }

    if method == "GET"
        && let Some(rest) = endpoint.strip_prefix("repos/")
        && let [owner, name, "actions", "jobs", job_id, "logs"] =
            rest.split('/').collect::<Vec<_>>()[..]
    {
        let (host, owner, name) = repository_key(&host, owner, name);
        let job_id = job_id.parse::<u64>().unwrap_or_default();
        if !state
            .job_logs
            .contains_key(&(host.clone(), owner.clone(), name.clone(), job_id))
        {
            return json_response(404, json!({ "message": "Not Found" }));
        }
        return Ok(Response::builder()
            .status(302)
            .header(
                "location",
                format!("https://{FAKE_LOG_HOST}/{host}/{owner}/{name}/{job_id}?signature=fake"),
            )
            .body(AsyncBody::empty())?);
    }

    if method == "GET"
        && parsed.host_str() == Some(FAKE_LOG_HOST)
        && let [host, owner, name, job_id] = endpoint.split('/').collect::<Vec<_>>()[..]
    {
        let job_id = job_id.parse::<u64>().unwrap_or_default();
        let key = (host.to_string(), owner.to_string(), name.to_string(), job_id);
        return match state.job_logs.get(&key) {
            Some(log) => Ok(Response::builder()
                .status(200)
                .body(AsyncBody::from(log.clone()))?),
            None => json_response(404, json!({ "message": "Not Found" })),
        };
    }

    if method == "GET"
        && let Some(rest) = endpoint.strip_prefix("repos/")
        && let [owner, name, "compare", range] = rest.splitn(4, '/').collect::<Vec<_>>()[..]
        && let Some((base, head)) = range.split_once("...")
    {
        let (host, owner, name) = repository_key(&host, owner, name);
        return match state
            .comparisons
            .get(&(host, owner, name, base.to_string(), head.to_string()))
        {
            Some(status) => json_response(200, json!({ "status": status })),
            None => json_response(404, json!({ "message": "Not Found" })),
        };
    }

    json_response(404, json!({ "message": "Not Found" }))
}

fn branch_pull_requests(
    state: &FakeGitHubState,
    host: &str,
    owner: &str,
    name: &str,
    head: &str,
) -> Value {
    let Some(repository) = state.repositories.get(&repository_key(host, owner, name)) else {
        return json!({
            "data": { "repository": null },
            "errors": [{ "type": "NOT_FOUND", "message": "Could not resolve to a Repository" }],
        });
    };
    let nodes = |owner: &str, name: &str| {
        let mut pull_requests = state
            .pull_requests
            .get(&repository_key(host, owner, name))
            .cloned()
            .unwrap_or_default();
        pull_requests.retain(|pull_request| pull_request.head_ref_name == head);
        pull_requests.reverse();
        pull_requests
            .into_iter()
            .map(|pull_request| pull_request_node(host, owner, name, &pull_request))
            .collect::<Vec<_>>()
    };
    let parent = repository
        .parent
        .as_ref()
        .map(|(parent_owner, parent_name)| {
            json!({
                "name": parent_name,
                "owner": { "login": parent_owner },
                "pullRequests": { "nodes": nodes(parent_owner, parent_name) },
            })
        });
    json!({
        "data": {
            "repository": {
                "defaultBranchRef": { "name": repository.default_branch },
                "pullRequests": { "nodes": nodes(owner, name) },
                "parent": parent,
            }
        }
    })
}

fn pull_request_by_number(
    state: &FakeGitHubState,
    host: &str,
    owner: &str,
    name: &str,
    number: u64,
) -> Value {
    if !state
        .repositories
        .contains_key(&repository_key(host, owner, name))
    {
        return json!({
            "data": { "repository": null },
            "errors": [{ "type": "NOT_FOUND", "message": "Could not resolve to a Repository" }],
        });
    }
    let pull_request = state
        .pull_requests
        .get(&repository_key(host, owner, name))
        .and_then(|pull_requests| {
            pull_requests
                .iter()
                .find(|pull_request| pull_request.number == number)
        })
        .map(|pull_request| pull_request_node(host, owner, name, pull_request));
    json!({ "data": { "repository": { "pullRequest": pull_request } } })
}

fn pull_request_node(host: &str, owner: &str, name: &str, pull_request: &FakePullRequest) -> Value {
    json!({
        "number": pull_request.number,
        "title": pull_request.title,
        "body": pull_request.body,
        "url": format!("https://{host}/{owner}/{name}/pull/{}", pull_request.number),
        "state": pull_request.state,
        "isDraft": pull_request.is_draft,
        "closedAt": pull_request.closed_at,
        "headRefName": pull_request.head_ref_name,
        "headRefOid": pull_request.head_sha,
        "headRepository": {
            "name": pull_request.head_repository,
            "owner": { "login": pull_request.head_owner },
        },
        "reviewDecision": pull_request.review_decision,
        "mergeable": pull_request.mergeable,
        "reviewThreads": review_threads_page(pull_request, None),
        "commits": {
            "nodes": [{
                "commit": {
                    "statusCheckRollup": pull_request.checks.map(|state| json!({ "state": state })),
                }
            }]
        },
    })
}

/// A page of Review Conversations. Cursors are the index of the first
/// conversation on the next page.
fn review_threads_page(pull_request: &FakePullRequest, after: Option<&str>) -> Value {
    let start = after
        .and_then(|after| after.parse::<usize>().ok())
        .unwrap_or(0)
        .min(pull_request.review_conversations.len());
    let end = (start + REVIEW_CONVERSATION_PAGE_SIZE).min(pull_request.review_conversations.len());
    let has_next_page = end < pull_request.review_conversations.len();
    json!({
        "pageInfo": {
            "hasNextPage": has_next_page,
            "endCursor": has_next_page.then(|| end.to_string()),
        },
        "nodes": pull_request.review_conversations[start..end]
            .iter()
            .enumerate()
            .map(|(offset, conversation)| {
                review_conversation_node(pull_request, start + offset, conversation)
            })
            .collect::<Vec<_>>(),
    })
}

fn review_conversation_node(
    pull_request: &FakePullRequest,
    index: usize,
    conversation: &FakeReviewConversation,
) -> Value {
    let (line, start_line) = if conversation.is_outdated {
        (None, None)
    } else {
        (conversation.line, conversation.start_line)
    };
    json!({
        "id": review_conversation_id(pull_request, index, conversation),
        "isResolved": conversation.is_resolved,
        "isOutdated": conversation.is_outdated,
        "path": conversation.path,
        "line": line,
        "startLine": start_line,
        "originalLine": conversation.original_line,
        "originalStartLine": conversation.original_start_line,
        "diffSide": "RIGHT",
        "resolvedBy": conversation.resolved_by.as_ref().map(|login| json!({ "login": login })),
        "viewerCanReply": !conversation.read_only,
        "viewerCanResolve": !conversation.read_only && !conversation.is_resolved,
        "viewerCanUnresolve": !conversation.read_only && conversation.is_resolved,
        "comments": comments_page(&conversation.comments, None),
    })
}

/// How many comments the fake returns per page, as GitHub does for `first: 100`.
const COMMENT_PAGE_SIZE: usize = 100;

/// A page of comments. Cursors are the index of the first comment on the next page.
fn comments_page(comments: &[FakeComment], after: Option<&str>) -> Value {
    let start = after
        .and_then(|after| after.parse::<usize>().ok())
        .unwrap_or(0)
        .min(comments.len());
    let end = (start + COMMENT_PAGE_SIZE).min(comments.len());
    let has_next_page = end < comments.len();
    json!({
        "pageInfo": {
            "hasNextPage": has_next_page,
            "endCursor": has_next_page.then(|| end.to_string()),
        },
        "nodes": comments[start..end]
            .iter()
            .map(|comment| json!({
                "id": comment.id,
                "author": comment.author.as_ref().map(|login| json!({ "login": login })),
                "body": comment.body,
                "createdAt": comment.created_at,
                "publishedAt": comment.published_at.as_ref().unwrap_or(&comment.created_at),
                "url": format!("https://github.com/comment/{}", comment.id),
                "diffHunk": comment.diff_hunk,
            }))
            .collect::<Vec<_>>(),
    })
}

/// Answers the queries and mutations of Review Conversations and PR Comments.
fn handle_discussion_request(
    state: &mut FakeGitHubState,
    host: &str,
    query: &str,
    variables: Option<Value>,
) -> Option<Value> {
    let variables = variables.unwrap_or_default();
    let variable = |name: &str| {
        variables
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let number = variables
        .get("number")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let pull_request = |state: &FakeGitHubState| {
        state
            .pull_requests
            .get(&repository_key(
                host,
                &variable("owner").unwrap_or_default(),
                &variable("name").unwrap_or_default(),
            ))
            .and_then(|pull_requests| {
                pull_requests
                    .iter()
                    .find(|pull_request| pull_request.number == number)
            })
            .cloned()
    };

    if query.contains("query PullRequestReviewConversations(") {
        let after = variable("after");
        return Some(match pull_request(state) {
            Some(pull_request) => json!({ "data": { "repository": { "pullRequest": {
                "reviewThreads": review_threads_page(&pull_request, after.as_deref()),
            } } } }),
            None => json!({ "data": { "repository": { "pullRequest": null } } }),
        });
    }
    if query.contains("query PullRequestComments(") {
        let after = variable("after");
        return Some(match pull_request(state) {
            Some(pull_request) => json!({ "data": { "repository": { "pullRequest": {
                "comments": comments_page(&pull_request.pr_comments, after.as_deref()),
            } } } }),
            None => json!({ "data": { "repository": { "pullRequest": null } } }),
        });
    }

    let id = variable("id").or_else(|| variable("threadId"))?;
    let viewer_login = state.viewer_login.clone();
    let conversation = state
        .pull_requests
        .values_mut()
        .flatten()
        .find_map(|pull_request| {
            let number = pull_request.number;
            pull_request
                .review_conversations
                .iter_mut()
                .enumerate()
                .find(|(index, conversation)| {
                    conversation.id == id
                        || (conversation.id.is_empty() && format!("{number}-{index}") == id)
                })
                .map(|(_, conversation)| conversation)
        });

    if query.contains("query ReviewConversationComments(") {
        let after = variable("after");
        return Some(match conversation {
            Some(conversation) => json!({ "data": { "node": {
                "comments": comments_page(&conversation.comments, after.as_deref()),
            } } }),
            None => json!({ "data": { "node": null } }),
        });
    }

    let field = if query.contains("mutation AddReviewConversationReply(") {
        "addPullRequestReviewThreadReply"
    } else if query.contains("mutation ResolveReviewConversation(") {
        "resolveReviewThread"
    } else if query.contains("mutation UnresolveReviewConversation(") {
        "unresolveReviewThread"
    } else {
        return None;
    };
    let Some(conversation) = conversation else {
        return Some(json!({
            "data": { field: null },
            "errors": [{
                "type": "NOT_FOUND",
                "path": [field],
                "message": format!("Could not resolve to a node with the global id of '{id}'"),
            }],
        }));
    };
    if conversation.read_only {
        return Some(json!({
            "data": { field: null },
            "errors": [{
                "type": "FORBIDDEN",
                "path": [field],
                "message": "Resource not accessible by personal access token",
            }],
        }));
    }
    match field {
        "addPullRequestReviewThreadReply" => {
            let index = conversation.comments.len();
            conversation.comments.push(FakeComment {
                id: format!("{id}-reply-{index}"),
                author: Some(viewer_login),
                body: variable("body").unwrap_or_default(),
                created_at: "2026-01-02T00:00:00Z".to_string(),
                published_at: None,
                diff_hunk: String::new(),
            });
            Some(json!({ "data": { field: { "comment": { "id": format!("{id}-reply-{index}") } } } }))
        }
        _ => {
            let resolved = field == "resolveReviewThread";
            conversation.is_resolved = resolved;
            conversation.resolved_by = resolved.then_some(viewer_login);
            Some(json!({ "data": { field: { "thread": { "id": id, "isResolved": resolved } } } }))
        }
    }
}

/// Where the fake redirects job log downloads, as GitHub does to blob storage.
pub const FAKE_LOG_HOST: &str = "logs.fake-github.test";

/// How many check contexts the fake returns per page, as GitHub does for `first: 100`.
const CHECK_CONTEXT_PAGE_SIZE: usize = 100;

fn pull_request_checks(state: &FakeGitHubState, host: &str, variables: &Value) -> Value {
    let variable = |name: &str| {
        variables
            .get(name)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let (owner, name) = (variable("owner"), variable("name"));
    let number = variables
        .get("number")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let Some(pull_request) = state
        .pull_requests
        .get(&repository_key(host, &owner, &name))
        .and_then(|pull_requests| {
            pull_requests
                .iter()
                .find(|pull_request| pull_request.number == number)
        })
    else {
        return json!({ "data": { "repository": { "pullRequest": null } } });
    };
    let contexts = &pull_request.check_contexts;
    let start = variable("after")
        .parse::<usize>()
        .unwrap_or(0)
        .min(contexts.len());
    let end = (start + CHECK_CONTEXT_PAGE_SIZE).min(contexts.len());
    let has_next_page = end < contexts.len();
    let nodes = contexts[start..end]
        .iter()
        .map(|check| match check {
            FakeCheck::ActionsJob {
                id,
                workflow,
                name: job_name,
                status,
                conclusion,
            } => json!({
                "__typename": "CheckRun",
                "name": job_name,
                "status": status,
                "conclusion": conclusion,
                "detailsUrl": format!("https://{host}/{owner}/{name}/actions/runs/1/job/{id}"),
                "databaseId": id,
                "checkSuite": {
                    "app": { "slug": "github-actions" },
                    "repository": { "name": name, "owner": { "login": owner } },
                    "workflowRun": { "event": "pull_request", "workflow": { "name": workflow } },
                },
            }),
            FakeCheck::CheckRun {
                app,
                name: run_name,
                status,
                conclusion,
                url,
            } => json!({
                "__typename": "CheckRun",
                "name": run_name,
                "status": status,
                "conclusion": conclusion,
                "detailsUrl": url,
                "databaseId": 999,
                "checkSuite": {
                    "app": { "slug": app },
                    "repository": { "name": name, "owner": { "login": owner } },
                    "workflowRun": null,
                },
            }),
            FakeCheck::Status {
                context,
                state,
                url,
            } => json!({
                "__typename": "StatusContext",
                "context": context,
                "state": state,
                "targetUrl": url,
            }),
        })
        .collect::<Vec<_>>();
    let rollup = (!contexts.is_empty()).then(|| {
        json!({
            "contexts": {
                "pageInfo": {
                    "hasNextPage": has_next_page,
                    "endCursor": has_next_page.then(|| end.to_string()),
                },
                "nodes": nodes,
            }
        })
    });
    json!({ "data": { "repository": { "pullRequest": {
        "headRefName": pull_request.head_ref_name,
        "headRefOid": pull_request.head_sha,
        "commits": { "nodes": [{ "commit": { "statusCheckRollup": rollup } }] },
    } } } })
}

fn json_response(status: u16, body: Value) -> Result<Response<AsyncBody>> {
    Ok(Response::builder()
        .status(status)
        .body(AsyncBody::from(body.to_string()))?)
}

/// Open pull requests, newest first, as `query OpenPullRequests` returns them.
fn open_pull_requests(state: &FakeGitHubState, host: &str, owner: &str, name: &str) -> Value {
    let Some(repository) = state.repositories.get(&repository_key(host, owner, name)) else {
        return json!({
            "data": { "repository": null },
            "errors": [{ "type": "NOT_FOUND", "message": "Could not resolve to a Repository" }],
        });
    };
    let nodes = |owner: &str, name: &str| {
        let mut pull_requests = state
            .pull_requests
            .get(&repository_key(host, owner, name))
            .cloned()
            .unwrap_or_default();
        pull_requests.retain(|pull_request| pull_request.state == "OPEN");
        pull_requests.reverse();
        pull_requests
            .into_iter()
            .map(|pull_request| {
                json!({
                    "number": pull_request.number,
                    "title": pull_request.title,
                    "headRefName": pull_request.head_ref_name,
                })
            })
            .collect::<Vec<_>>()
    };
    let parent = repository
        .parent
        .as_ref()
        .map(|(parent_owner, parent_name)| {
            json!({
                "name": parent_name,
                "owner": { "login": parent_owner },
                "pullRequests": { "nodes": nodes(parent_owner, parent_name) },
            })
        });
    json!({
        "data": {
            "repository": {
                "pullRequests": { "nodes": nodes(owner, name) },
                "parent": parent,
            }
        }
    })
}

fn repository_with_parent(state: &FakeGitHubState, host: &str, owner: &str, name: &str) -> Value {
    let Some(repository) = state.repositories.get(&repository_key(host, owner, name)) else {
        return json!({
            "data": { "repository": null },
            "errors": [{ "type": "NOT_FOUND", "message": "Could not resolve to a Repository" }],
        });
    };
    let parent = repository
        .parent
        .as_ref()
        .map(|(parent_owner, parent_name)| {
            let parent = state
                .repositories
                .get(&repository_key(host, parent_owner, parent_name));
            json!({
                "name": parent_name,
                "owner": { "login": parent_owner },
                "defaultBranchRef": parent.map(|parent| json!({ "name": parent.default_branch })),
                "refs": parent.map(|parent| branch_refs(state, host, parent_owner, parent_name, parent)),
            })
        });
    json!({
        "data": {
            "repository": {
                "defaultBranchRef": { "name": repository.default_branch },
                "refs": branch_refs(state, host, owner, name, repository),
                "parent": parent,
            }
        }
    })
}

/// The first 100 branches of `owner/name` by most recent commit, as the
/// `refs` connection of `RepositoryWithParent` returns them.
fn branch_refs(
    state: &FakeGitHubState,
    host: &str,
    owner: &str,
    name: &str,
    repository: &FakeRepository,
) -> Value {
    let mut branches = state
        .branches
        .get(&repository_key(host, owner, name))
        .cloned()
        .unwrap_or_default();
    if !branches
        .iter()
        .any(|(branch, _)| *branch == repository.default_branch)
    {
        branches.push((repository.default_branch.clone(), String::new()));
    }
    branches.sort_by(|(_, first), (_, second)| second.cmp(first));
    let nodes = branches
        .into_iter()
        .take(crate::client::BRANCH_LIST_LIMIT)
        .map(|(branch, _)| json!({ "name": branch }))
        .collect::<Vec<_>>();
    json!({ "nodes": nodes })
}

/// `POST repos/{owner}/{name}/pulls`, with GitHub's validation errors for a
/// missing title and for a head that already has an open pull request.
fn create_pull_request(
    state: &mut FakeGitHubState,
    host: &str,
    owner: &str,
    name: &str,
    body: Value,
) -> Result<Response<AsyncBody>> {
    let key = repository_key(host, owner, name);
    if !state.repositories.contains_key(&key) {
        return json_response(404, json!({ "message": "Not Found" }));
    }
    if state.read_only.contains(&key) {
        return json_response(
            403,
            json!({ "message": "Resource not accessible by personal access token" }),
        );
    }
    let field = |name: &str| {
        body.get(name)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let (title, head) = (field("title"), field("head"));
    if title.is_empty() {
        return json_response(
            422,
            json!({
                "message": "Validation Failed",
                "errors": [{ "resource": "PullRequest", "field": "title", "code": "missing_field" }],
            }),
        );
    }
    let (head_owner, head_ref_name) = match head.split_once(':') {
        Some((head_owner, head_ref_name)) => (head_owner.to_string(), head_ref_name.to_string()),
        None => (owner.to_string(), head.clone()),
    };
    let pull_requests = state.pull_requests.entry(key).or_default();
    if pull_requests.iter().any(|pull_request| {
        pull_request.state == "OPEN"
            && pull_request.head_ref_name == head_ref_name
            && pull_request.head_owner.eq_ignore_ascii_case(&head_owner)
    }) {
        return json_response(
            422,
            json!({
                "message": "Validation Failed",
                "errors": [{
                    "resource": "PullRequest",
                    "code": "custom",
                    "message": format!("A pull request already exists for {head_owner}:{head_ref_name}."),
                }],
            }),
        );
    }
    let number = pull_requests
        .iter()
        .map(|pull_request| pull_request.number)
        .max()
        .unwrap_or_default()
        + 1;
    let draft = body.get("draft").and_then(Value::as_bool).unwrap_or(false);
    let head_sha = format!("{head_ref_name}-tip");
    pull_requests.push(FakePullRequest {
        title: title.clone(),
        body: field("body"),
        is_draft: draft,
        ..FakePullRequest::open(number, &head_owner, name, &head_ref_name, &head_sha)
    });
    json_response(
        201,
        json!({
            "number": number,
            "title": title,
            "body": field("body"),
            "html_url": format!("https://{host}/{owner}/{name}/pull/{number}"),
            "draft": draft,
            "head": {
                "ref": head_ref_name,
                "sha": head_sha,
                "repo": { "name": name, "owner": { "login": head_owner } },
            },
        }),
    )
}

/// The ID the fake gives a pull request in GraphQL.
fn pull_request_id(host: &str, owner: &str, name: &str, number: u64) -> String {
    let (host, owner, name) = repository_key(host, owner, name);
    format!("PR_{host}/{owner}/{name}/{number}")
}

fn merge_options(state: &FakeGitHubState, host: &str, variables: &Value) -> Value {
    let variable = |name: &str| {
        variables
            .get(name)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let (owner, name) = (variable("owner"), variable("name"));
    let number = variables
        .get("number")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let key = repository_key(host, &owner, &name);
    if !state.repositories.contains_key(&key) {
        return json!({
            "data": { "repository": null },
            "errors": [{ "type": "NOT_FOUND", "message": "Could not resolve to a Repository" }],
        });
    }
    let settings = state.merge_settings.get(&key).cloned().unwrap_or_default();
    let forbidden = state.merges_forbidden.contains(&key);
    let pull_request = state
        .pull_requests
        .get(&key)
        .and_then(|pull_requests| {
            pull_requests
                .iter()
                .find(|pull_request| pull_request.number == number)
        })
        .map(|pull_request| {
            json!({
                "id": pull_request_id(host, &owner, &name, number),
                "state": pull_request.state,
                "isDraft": pull_request.is_draft,
                "headRefName": pull_request.head_ref_name,
                "headRepository": {
                    "name": pull_request.head_repository,
                    "owner": { "login": pull_request.head_owner },
                },
                "mergeable": pull_request.mergeable,
                "mergeStateStatus": pull_request.merge_state_status,
                "reviewDecision": pull_request.review_decision,
                "viewerCanEnableAutoMerge": pull_request.viewer_can_enable_auto_merge
                    && !forbidden
                    && pull_request.auto_merge_method.is_none(),
                "viewerCanDisableAutoMerge": !forbidden && pull_request.auto_merge_method.is_some(),
                "autoMergeRequest": pull_request
                    .auto_merge_method
                    .map(|method| json!({ "mergeMethod": method })),
                "commits": {
                    "nodes": [{
                        "commit": {
                            "statusCheckRollup": pull_request.checks.map(|state| json!({ "state": state })),
                        }
                    }]
                },
            })
        });
    json!({
        "data": {
            "repository": {
                "mergeCommitAllowed": settings.merge_commit_allowed,
                "squashMergeAllowed": settings.squash_merge_allowed,
                "rebaseMergeAllowed": settings.rebase_merge_allowed,
                "deleteBranchOnMerge": settings.delete_branch_on_merge,
                "pullRequest": pull_request,
            }
        }
    })
}

fn set_auto_merge(state: &mut FakeGitHubState, variables: &Value, enable: bool) -> Value {
    let id = variables
        .get("pullRequestId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let forbidden = &state.merges_forbidden;
    let Some(pull_request) = state
        .pull_requests
        .iter_mut()
        .filter(|(key, _)| !forbidden.contains(*key))
        .flat_map(|((host, owner, name), pull_requests)| {
            pull_requests.iter_mut().map(move |pull_request| {
                (
                    pull_request_id(host, owner, name, pull_request.number),
                    pull_request,
                )
            })
        })
        .find(|(pull_request_id, _)| pull_request_id == id)
        .map(|(_, pull_request)| pull_request)
    else {
        return json!({
            "data": null,
            "errors": [{ "type": "FORBIDDEN", "message": "Resource not accessible by personal access token" }],
        });
    };
    if enable {
        let expected = variables
            .get("expectedHeadOid")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if expected != pull_request.head_sha {
            return json!({
                "data": null,
                "errors": [{ "type": "UNPROCESSABLE", "message": "Head sha didn't match expected head ref" }],
            });
        }
        pull_request.auto_merge_method = match variables.get("mergeMethod").and_then(Value::as_str)
        {
            Some("MERGE") => Some("MERGE"),
            Some("REBASE") => Some("REBASE"),
            _ => Some("SQUASH"),
        };
        json!({ "data": { "enablePullRequestAutoMerge": { "clientMutationId": null } } })
    } else {
        pull_request.auto_merge_method = None;
        json!({ "data": { "disablePullRequestAutoMerge": { "clientMutationId": null } } })
    }
}

/// `PUT repos/{owner}/{name}/pulls/{number}/merge`, with GitHub's errors for
/// a disallowed method, a pull request that can't be merged, and a head
/// other than the expected `sha`.
fn merge_pull_request(
    state: &mut FakeGitHubState,
    host: &str,
    owner: &str,
    name: &str,
    number: u64,
    body: Value,
) -> Result<Response<AsyncBody>> {
    let key = repository_key(host, owner, name);
    if !state.repositories.contains_key(&key) {
        return json_response(404, json!({ "message": "Not Found" }));
    }
    if state.merges_forbidden.contains(&key) {
        return json_response(
            403,
            json!({ "message": "Resource not accessible by personal access token" }),
        );
    }
    let settings = state.merge_settings.get(&key).cloned().unwrap_or_default();
    let Some(pull_request) = state.pull_requests.get_mut(&key).and_then(|pull_requests| {
        pull_requests
            .iter_mut()
            .find(|pull_request| pull_request.number == number)
    }) else {
        return json_response(404, json!({ "message": "Not Found" }));
    };
    let method = body
        .get("merge_method")
        .and_then(Value::as_str)
        .unwrap_or("merge");
    let allowed = match method {
        "squash" => settings.squash_merge_allowed,
        "rebase" => settings.rebase_merge_allowed,
        _ => settings.merge_commit_allowed,
    };
    if !allowed {
        return json_response(
            405,
            json!({ "message": format!("{method} merges are not allowed on this repository.") }),
        );
    }
    if pull_request.state != "OPEN"
        || pull_request.is_draft
        || pull_request.mergeable == "CONFLICTING"
        || matches!(
            pull_request.merge_state_status,
            "BLOCKED" | "BEHIND" | "DIRTY"
        )
    {
        return json_response(405, json!({ "message": "Pull Request is not mergeable" }));
    }
    if let Some(sha) = body.get("sha").and_then(Value::as_str)
        && sha != pull_request.head_sha
    {
        return json_response(
            409,
            json!({ "message": "Head branch was modified. Review and try the merge again." }),
        );
    }
    pull_request.state = "MERGED";
    pull_request.closed_at = Some("2026-06-01T00:00:00Z".to_string());
    json_response(
        200,
        json!({ "sha": "merge-commit", "merged": true, "message": "Pull Request successfully merged" }),
    )
}
