//! GitHub pull requests for the branches and Threads in Zed.
//!
//! Every call runs in the local Zed process with a token found on this
//! computer, so it works the same for local, SSH, WSL and container projects
//! (ADR 0011).

mod checks;
mod client;
mod hand_off;
mod merge;
mod persistence;
mod pull_request;
mod pull_request_store;
mod send_to_agent;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

#[cfg(test)]
mod archive_offer_tests;
#[cfg(test)]
mod checks_tests;
#[cfg(test)]
mod create_pull_request_tests;
#[cfg(test)]
mod freshness_tests;
#[cfg(test)]
mod hand_off_tests;
#[cfg(test)]
mod host_thread_tests;
#[cfg(test)]
mod link_by_hand_tests;
#[cfg(test)]
mod linked_pull_request_tests;
#[cfg(test)]
mod merge_tests;
#[cfg(test)]
mod pull_request_store_tests;
#[cfg(test)]
mod review_conversation_tests;
#[cfg(test)]
mod send_to_agent_tests;
#[cfg(test)]
mod watch_tests;

use std::sync::Arc;

use anyhow::Result;
use credentials_provider::CredentialsProvider;
use futures::{FutureExt as _, future::BoxFuture};
use gpui::{App, actions};
use http_client::HttpClient;
use settings::{RegisterSetting, Settings};

pub use checks::*;
pub use client::token_credentials_url;
pub use hand_off::*;
pub use merge::*;
pub use pull_request::*;
pub use pull_request_store::*;
pub use send_to_agent::*;

actions!(
    github,
    [
        /// Saves a GitHub token for a host in the system keychain. Zed uses it
        /// before environment variables and `gh`.
        SignIn,
        /// Deletes the GitHub token saved in Zed for a host.
        SignOut,
    ]
);

/// Runs the GitHub CLI.
pub trait GhCli: Send + Sync {
    /// Returns the token `gh auth token --hostname <host>` prints, or `None`
    /// when `gh` isn't installed or isn't signed in to that host.
    fn auth_token(&self, host: &str) -> BoxFuture<'static, Result<Option<String>>>;
}

/// The `gh` on this computer's `PATH`.
pub struct GhCommand;

impl GhCli for GhCommand {
    fn auth_token(&self, host: &str) -> BoxFuture<'static, Result<Option<String>>> {
        let host = host.to_string();
        async move {
            let output = util::command::new_command("gh")
                .args(["auth", "token", "--hostname", &host])
                .env("GH_PROMPT_DISABLED", "1")
                .stdin(util::command::Stdio::null())
                .output()
                .await;
            match output {
                Ok(output) if output.status.success() => {
                    Ok(Some(String::from_utf8(output.stdout)?.trim().to_string()))
                }
                Ok(_) => Ok(None),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error.into()),
            }
        }
        .boxed()
    }
}

/// Everything the integration reads from outside Zed. Tests replace each part.
#[derive(Clone)]
pub struct GitHubDependencies {
    pub http_client: Arc<dyn HttpClient>,
    pub credentials_provider: Arc<dyn CredentialsProvider>,
    pub env_var: Arc<dyn Fn(&str) -> Option<String> + Send + Sync>,
    pub gh: Arc<dyn GhCli>,
}

#[derive(Clone, Debug, RegisterSetting)]
pub struct GitHubSettings {
    /// Whether to make GitHub requests and show pull request badges.
    pub github_integration: bool,
}

impl Settings for GitHubSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        Self {
            github_integration: content
                .git
                .as_ref()
                .and_then(|git| git.github_integration)
                .unwrap_or(true),
        }
    }
}

pub fn init(cx: &mut App) {
    let dependencies = GitHubDependencies {
        http_client: cx.http_client(),
        credentials_provider: zed_credentials_provider::global(cx),
        env_var: Arc::new(|name| std::env::var(name).ok()),
        gh: Arc::new(GhCommand),
    };
    PullRequestStore::init_global(dependencies, cx);
}
