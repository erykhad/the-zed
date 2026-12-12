use std::path::PathBuf;

use agent_ui::ThreadId;
use gpui::{App, Context};

use super::{FolderLookup, PullRequestStore};
use crate::merge::UnpushedCommits;
use crate::pull_request::{BranchPullRequest, PullRequestKey};

/// The offer to archive a Thread whose Linked Pull Requests have all
/// finished. Zed only offers it; archiving is up to the developer.
#[derive(Clone, Debug, PartialEq)]
pub struct ArchiveOffer {
    /// The finished pull requests, in the Thread's folder order.
    pub pull_requests: Vec<PullRequestKey>,
    /// The Thread's repositories with work that archiving may leave behind.
    pub warnings: Vec<ArchiveWarning>,
}

/// A repository of the Thread with commits not pushed, or no pull request.
#[derive(Clone, Debug, PartialEq)]
pub struct ArchiveWarning {
    pub folder: PathBuf,
    pub has_pull_request: bool,
    pub unpushed_commits: Option<UnpushedCommits>,
}

impl ArchiveWarning {
    /// For example "app: no pull request, 2 commits not pushed".
    pub fn label(&self) -> String {
        let folder = self
            .folder
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.folder.to_string_lossy().into_owned());
        let mut parts = Vec::new();
        if !self.has_pull_request {
            parts.push("no pull request".to_string());
        }
        if let Some(unpushed) = &self.unpushed_commits {
            parts.push(match unpushed.count {
                Some(1) => "1 commit not pushed".to_string(),
                Some(count) => format!("{count} commits not pushed"),
                None => "commits not pushed".to_string(),
            });
        }
        format!("{folder}: {}", parts.join(", "))
    }
}

impl PullRequestStore {
    /// The offer to archive the Thread, once every Linked Pull Request of it
    /// is finished, unless the developer declined it for the same finished
    /// pull requests. `None` while a repository of the Thread is still
    /// being looked up.
    pub fn archive_offer(&self, thread_id: ThreadId, cx: &App) -> Option<ArchiveOffer> {
        let offer = self.finished_thread_offer(thread_id, cx)?;
        let declined = self
            .declined_archive_offers
            .get(&thread_id)
            .is_some_and(|declined| *declined == offer.pull_requests);
        (!declined).then_some(offer)
    }

    /// Hides the archive offer until the Thread's finished pull requests change.
    pub fn dismiss_archive_offer(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        if let Some(offer) = self.finished_thread_offer(thread_id, cx) {
            self.declined_archive_offers
                .insert(thread_id, offer.pull_requests);
            cx.notify();
        }
    }

    fn finished_thread_offer(&self, thread_id: ThreadId, cx: &App) -> Option<ArchiveOffer> {
        let linked = self.linked_pull_requests(thread_id, cx);
        if linked.is_empty() || !linked.iter().all(|linked| linked.is_finished) {
            return None;
        }
        let thread = self.threads.get(&thread_id)?;
        let mut warnings = Vec::new();
        for folder in &thread.folders {
            let pull_request = linked
                .iter()
                .find(|linked| linked.folder == folder.path)
                .map(|linked| &linked.pull_request);
            let lookup = match self.folder_lookup(&thread.metadata, folder, cx) {
                FolderLookup::Branch(key) => self.branch_lookups.get(&key)?,
                FolderLookup::Link(key) => {
                    let still_reading = self
                        .link_lookups
                        .get(&key)
                        .is_some_and(|lookup| lookup.refresh.is_some());
                    if pull_request.is_none() && still_reading {
                        return None;
                    }
                    // The repository isn't open, so its commits are unknown.
                    if pull_request.is_none() {
                        warnings.push(ArchiveWarning {
                            folder: folder.path.clone(),
                            has_pull_request: false,
                            unpushed_commits: None,
                        });
                    }
                    continue;
                }
                // Not a repository Zed knows a branch of.
                FolderLookup::None => continue,
            };
            if pull_request.is_none() && lookup.status == BranchPullRequest::Loading {
                return None;
            }
            let unpushed_commits = lookup
                .branch
                .unpushed_commits(pull_request.map(|pull_request| &pull_request.head_sha));
            if pull_request.is_none() || unpushed_commits.is_some() {
                warnings.push(ArchiveWarning {
                    folder: folder.path.clone(),
                    has_pull_request: pull_request.is_some(),
                    unpushed_commits,
                });
            }
        }
        Some(ArchiveOffer {
            pull_requests: linked
                .into_iter()
                .map(|linked| linked.pull_request.key)
                .collect(),
            warnings,
        })
    }
}
