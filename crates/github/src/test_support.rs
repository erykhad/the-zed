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
    pub is_resolved: bool,
}

impl FakeReviewConversation {
    pub fn unresolved() -> Self {
        Self { is_resolved: false }
    }

    pub fn resolved() -> Self {
        Self { is_resolved: true }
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
    /// Pull requests by the `(host, owner, name)` of their base repository.
    pull_requests: HashMap<(String, String, String), Vec<FakePullRequest>>,
    comparisons: HashMap<(String, String, String, String, String), String>,
    rate_limits: VecDeque<u64>,
    requests: Vec<FakeRequest>,
    /// Repositories where creating a pull request is forbidden.
    read_only: HashSet<(String, String, String)>,
    merge_settings: HashMap<(String, String, String), FakeMergeSettings>,
    /// Repositories where merging and deleting branches is forbidden.
    merges_forbidden: HashSet<(String, String, String)>,
    /// `owner/name:branch` of each branch deleted through the API.
    deleted_branches: Vec<String>,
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
        Self::default()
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

    /// Makes the next request fail with a rate limit that asks to retry after `seconds`.
    pub fn rate_limit_next_request(&self, seconds: u64) {
        self.state.lock().rate_limits.push_back(seconds);
    }

    pub fn requests(&self) -> Vec<FakeRequest> {
        self.state.lock().requests.clone()
    }

    pub fn take_requests(&self) -> Vec<FakeRequest> {
        std::mem::take(&mut self.state.lock().requests)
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

    let mut state = state.lock();
    state.requests.push(FakeRequest {
        method: method.clone(),
        url: url.clone(),
        authorization,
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
        let query = body
            .as_ref()
            .and_then(|body| body.get("query"))
            .and_then(Value::as_str)
            .unwrap_or_default();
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
            .map(|conversation| json!({ "isResolved": conversation.is_resolved }))
            .collect::<Vec<_>>(),
    })
}

fn json_response(status: u16, body: Value) -> Result<Response<AsyncBody>> {
    Ok(Response::builder()
        .status(status)
        .body(AsyncBody::from(body.to_string()))?)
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
            let default_branch = state
                .repositories
                .get(&repository_key(host, parent_owner, parent_name))
                .map(|parent| json!({ "name": parent.default_branch }));
            json!({
                "name": parent_name,
                "owner": { "login": parent_owner },
                "defaultBranchRef": default_branch,
            })
        });
    json!({
        "data": {
            "repository": {
                "defaultBranchRef": { "name": repository.default_branch },
                "parent": parent,
            }
        }
    })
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
