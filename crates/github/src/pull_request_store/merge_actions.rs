use gpui::{AppContext as _, Context, Task};
use util::ResultExt as _;

use super::{PullRequestStore, RefreshReason};
use crate::merge::{MergeError, MergeMethod, MergeOptions, UnpushedCommits};
use crate::persistence::GitHubDb;
use crate::pull_request::PullRequestKey;

impl PullRequestStore {
    /// Reads from GitHub how the pull request can be merged right now.
    pub fn merge_options(
        &self,
        key: &PullRequestKey,
        cx: &mut Context<Self>,
    ) -> Task<Result<MergeOptions, MergeError>> {
        let client = self.client.clone();
        let db = GitHubDb::global(cx);
        let key = key.clone();
        cx.spawn(async move |_, cx| {
            let host = key.repository.host.clone();
            let token = client
                .token(&host, cx)
                .await
                .ok_or(MergeError::MissingToken(host))?;
            let loaded = client.merge_options(&key, &token).await?;
            let last_method = cx
                .background_spawn({
                    let repository = key.repository.clone();
                    async move { db.last_merge_method(&repository) }
                })
                .await
                .log_err()
                .flatten();
            let default_method = last_method
                .filter(|method| loaded.allowed_methods.contains(method))
                .or_else(|| loaded.allowed_methods.first().copied());
            Ok(MergeOptions {
                key,
                pull_request_id: loaded.pull_request_id,
                allowed_methods: loaded.allowed_methods,
                default_method,
                blocker: loaded.blocker,
                auto_merge: loaded.auto_merge,
                head_branch: loaded.head_branch,
                deletes_branch_on_merge: loaded.deletes_branch_on_merge,
            })
        })
    }

    /// Merges the pull request, only if its head is still
    /// `expected_head_sha`: the head the user looked at. The method becomes
    /// the repository's default.
    pub fn merge_pull_request(
        &mut self,
        key: &PullRequestKey,
        method: MergeMethod,
        expected_head_sha: &str,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), MergeError>> {
        let client = self.client.clone();
        let key = key.clone();
        let expected_head_sha = expected_head_sha.to_string();
        cx.spawn(async move |this, cx| {
            let host = key.repository.host.clone();
            let token = client
                .token(&host, cx)
                .await
                .ok_or(MergeError::MissingToken(host))?;
            client
                .merge(&key, method, &expected_head_sha, &token)
                .await?;
            this.update(cx, |this, cx| {
                this.save_merge_method(&key, method, cx);
                this.refresh_pull_request(&key, cx);
            })
            .ok();
            Ok(())
        })
    }

    /// Turns on auto-merge, so GitHub merges once the pending checks pass.
    /// The method becomes the repository's default.
    pub fn enable_auto_merge(
        &mut self,
        options: &MergeOptions,
        method: MergeMethod,
        expected_head_sha: &str,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), MergeError>> {
        let client = self.client.clone();
        let key = options.key.clone();
        let pull_request_id = options.pull_request_id.clone();
        let expected_head_sha = expected_head_sha.to_string();
        cx.spawn(async move |this, cx| {
            let host = key.repository.host.clone();
            let token = client
                .token(&host, cx)
                .await
                .ok_or_else(|| MergeError::MissingToken(host.clone()))?;
            client
                .enable_auto_merge(&host, &pull_request_id, method, &expected_head_sha, &token)
                .await?;
            this.update(cx, |this, cx| {
                this.save_merge_method(&key, method, cx);
                this.refresh_pull_request(&key, cx);
            })
            .ok();
            Ok(())
        })
    }

    pub fn disable_auto_merge(
        &mut self,
        options: &MergeOptions,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), MergeError>> {
        let client = self.client.clone();
        let key = options.key.clone();
        let pull_request_id = options.pull_request_id.clone();
        cx.spawn(async move |this, cx| {
            let host = key.repository.host.clone();
            let token = client
                .token(&host, cx)
                .await
                .ok_or_else(|| MergeError::MissingToken(host.clone()))?;
            client
                .disable_auto_merge(&host, &pull_request_id, &token)
                .await?;
            this.update(cx, |this, cx| this.refresh_pull_request(&key, cx))
                .ok();
            Ok(())
        })
    }

    /// Deletes the pull request's branch on GitHub. Local branches and
    /// worktrees are left alone.
    pub fn delete_remote_branch(
        &mut self,
        options: &MergeOptions,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), MergeError>> {
        let client = self.client.clone();
        let Some((repository, branch)) = options.head_branch.clone() else {
            return Task::ready(Err(MergeError::NotFound));
        };
        cx.spawn(async move |_, cx| {
            let host = repository.host.clone();
            let token = client
                .token(&host, cx)
                .await
                .ok_or(MergeError::MissingToken(host))?;
            client.delete_branch(&repository, &branch, &token).await
        })
    }

    /// Local commits that the pull request lacks, on a branch Zed shows it
    /// for: the checked-out branch or a Thread Branch whose tip isn't the
    /// pull request's head and is ahead of its upstream, or has no upstream.
    pub fn unpushed_commits(&self, key: &PullRequestKey) -> Option<UnpushedCommits> {
        let head_sha = self.pull_request(key)?.head_sha;
        self.branch_lookups
            .values()
            .filter(|lookup| {
                lookup
                    .status
                    .pull_request()
                    .is_some_and(|pull_request| pull_request.key == *key)
                    || lookup.links.contains_key(key)
            })
            .filter_map(|lookup| {
                let tip = lookup.branch.tip.as_ref()?;
                if *tip == head_sha {
                    return None;
                }
                let count = match lookup.branch.ahead {
                    Some(0) => return None,
                    Some(ahead) => Some(ahead),
                    None if lookup.branch.upstream_ref.is_some() => return None,
                    None => None,
                };
                Some(UnpushedCommits {
                    branch: lookup.branch.name.clone(),
                    count,
                })
            })
            .max_by_key(|unpushed| unpushed.count)
    }

    fn save_merge_method(&self, key: &PullRequestKey, method: MergeMethod, cx: &mut Context<Self>) {
        let db = GitHubDb::global(cx);
        let repository = key.repository.clone();
        cx.background_spawn(
            async move { db.save_merge_method(&repository, method).await.log_err() },
        )
        .detach();
    }

    /// Reads the pull request again after Zed changed it on GitHub.
    fn refresh_pull_request(&mut self, key: &PullRequestKey, cx: &mut Context<Self>) {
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
            .map(|(lookup_key, _)| lookup_key.clone())
            .collect::<Vec<_>>();
        for lookup_key in branch_keys {
            // Like a push, the change must replace a lookup that may predate it.
            self.start_refresh(lookup_key, RefreshReason::Pushed, cx);
        }
        if self.link_lookups.contains_key(key) {
            self.start_link_refresh(key.clone(), RefreshReason::Pushed, cx);
        }
    }
}
