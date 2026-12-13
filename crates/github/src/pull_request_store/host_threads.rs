//! Threads that run in a remote's Host (ADR 0012) keep their Thread Branch,
//! Linked Pull Requests and Watches in the Host's record, so every Zed app
//! shows the same ones. For those Threads the store's own rows are a cache
//! of the Host's record: the Host reads the Thread Branch, and every link or
//! Watch change goes to the Host, which sends the result back. Finding pull
//! requests and polling GitHub stay here (ADR 0011).

use std::path::{Path, PathBuf};

use agent_client_protocol::v2::schema as acp;
use agent_servers::{AcpV2Connection, HostConnectionEvent, HostConnectionState};
use agent_ui::ThreadId;
use agent_ui::thread_metadata_store::{ThreadMetadata, ThreadMetadataStore};
use anyhow::{Result, anyhow};
use gpui::{App, Context, Entity, Task, TaskExt as _, WeakEntity};

use super::{DatabaseWrite, PullRequestStore};
use crate::persistence::{Link, ThreadFolder};
use crate::pull_request::{GitHubRepository, LinkSource, PullRequestKey};
use util::ResultExt as _;

/// The Host connection that reported a Thread, and the Thread's session.
#[derive(Clone)]
pub(super) struct HostThreadLink {
    state: WeakEntity<HostConnectionState>,
    session_id: acp::SessionId,
}

impl PullRequestStore {
    pub(super) fn track_host_connection(
        &mut self,
        state: Entity<HostConnectionState>,
        cx: &mut Context<Self>,
    ) {
        self.host_connections
            .retain(|known| known.upgrade().is_some());
        self.host_connections.push(state.downgrade());
        cx.subscribe(&state, |this, state, event, cx| match event {
            HostConnectionEvent::Connected => this.read_host_threads(&state, cx),
            HostConnectionEvent::ThreadGitHubChanged(session_id) => {
                this.host_thread_changed(&state, session_id, cx)
            }
            _ => {}
        })
        .detach();
    }

    /// Asks a Host that just connected for the fields of every Thread of its
    /// agent no live Host connection reports yet. The Host fails the
    /// sessions it has no record of.
    fn read_host_threads(&mut self, state: &Entity<HostConnectionState>, cx: &mut Context<Self>) {
        let Some(thread_metadata) = ThreadMetadataStore::try_global(cx) else {
            return;
        };
        let agent_id = state.read(cx).agent_id().clone();
        let session_ids = thread_metadata
            .read(cx)
            .entries()
            .filter(|metadata| metadata.agent_id == agent_id)
            .filter(|metadata| {
                self.host_threads
                    .get(&metadata.thread_id)
                    .is_none_or(|link| link.state.upgrade().is_none())
            })
            .filter_map(|metadata| metadata.session_id.clone())
            .collect::<Vec<_>>();
        for session_id in session_ids {
            // A session the Host doesn't know isn't one of its Threads.
            state
                .update(cx, |state, cx| state.read_github(session_id, cx))
                .detach();
        }
    }

    fn host_thread_changed(
        &mut self,
        state: &Entity<HostConnectionState>,
        session_id: &acp::SessionId,
        cx: &mut Context<Self>,
    ) {
        let Some(thread_metadata) = ThreadMetadataStore::try_global(cx) else {
            return;
        };
        let agent_id = state.read(cx).agent_id().clone();
        let Some(thread_id) = thread_metadata
            .read(cx)
            .entry_by_session(session_id)
            .filter(|metadata| metadata.agent_id == agent_id)
            .map(|metadata| metadata.thread_id)
        else {
            return;
        };
        self.host_threads.insert(
            thread_id,
            HostThreadLink {
                state: state.downgrade(),
                session_id: session_id.clone(),
            },
        );
        self.apply_host_record(thread_id, cx);
    }

    /// The Host connection of a Thread that runs in a Host, linking it the
    /// first time: through the connection its loaded Thread runs on, or a
    /// connection that reported it. `None` for any other Thread.
    pub(super) fn link_host_thread(
        &mut self,
        metadata: &ThreadMetadata,
        cx: &App,
    ) -> Option<(HostThreadLink, bool)> {
        if let Some(link) = self.host_threads.get(&metadata.thread_id) {
            return Some((link.clone(), false));
        }
        let session_id = metadata.session_id.as_ref()?;
        let from_loaded_thread = self.loaded_thread_host(session_id, cx);
        let state = from_loaded_thread
            .map(|state| state.downgrade())
            .or_else(|| {
                self.host_connections.iter().find_map(|state| {
                    let entity = state.upgrade()?;
                    let host = entity.read(cx);
                    (*host.agent_id() == metadata.agent_id && host.github(session_id).is_some())
                        .then(|| state.clone())
                })
            })?;
        let link = HostThreadLink {
            state,
            session_id: session_id.clone(),
        };
        self.host_threads.insert(metadata.thread_id, link.clone());
        Some((link, true))
    }

    /// The Host connection of the loaded Thread with this session, if it runs
    /// in a Host.
    fn loaded_thread_host(
        &self,
        session_id: &acp::SessionId,
        cx: &App,
    ) -> Option<Entity<HostConnectionState>> {
        self.acp_threads.iter().find_map(|thread| {
            let thread = thread.upgrade()?;
            let thread = thread.read(cx);
            if thread.session_id() != session_id {
                return None;
            }
            let connection = thread.connection().clone().downcast::<AcpV2Connection>()?;
            connection.host().cloned()
        })
    }

    /// The Host connection to wake a Host Thread through: the one its
    /// loaded Thread runs on, or the one that reported it, which needs no
    /// loaded Thread. `None` for a Thread that doesn't run in a Host as far
    /// as the store knows, and an error while Zed can't reach its Host.
    pub(super) fn host_for_wake_up(
        &self,
        thread_id: ThreadId,
        cx: &App,
    ) -> Option<Result<(Entity<HostConnectionState>, acp::SessionId)>> {
        let session_id = ThreadMetadataStore::try_global(cx)?
            .read(cx)
            .entry(thread_id)?
            .session_id
            .clone()?;
        if let Some(state) = self
            .loaded_thread_host(&session_id, cx)
            .filter(|state| state.read(cx).is_connected())
        {
            return Some(Ok((state, session_id)));
        }
        self.host_state(thread_id, cx)
    }

    /// Shows a Thread the store just linked to its Host the Host's record,
    /// reading it first if the connection doesn't have it.
    pub(super) fn host_thread_linked(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        let Some(link) = self.host_threads.get(&thread_id).cloned() else {
            return;
        };
        let Some(state) = link.state.upgrade() else {
            return;
        };
        if state.read(cx).github(&link.session_id).is_some() {
            self.apply_host_record(thread_id, cx);
        } else {
            state
                .update(cx, |state, cx| state.read_github(link.session_id, cx))
                .detach_and_log_err(cx);
        }
    }

    /// Replaces the Thread's folders and Watches with the Host's record.
    fn apply_host_record(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        let Some(link) = self.host_threads.get(&thread_id) else {
            return;
        };
        let Some(github) = link
            .state
            .upgrade()
            .and_then(|state| state.read(cx).github(&link.session_id).cloned())
        else {
            return;
        };
        let Some(thread) = self.threads.get_mut(&thread_id) else {
            return;
        };
        let folders = github
            .folders
            .iter()
            .map(|folder| ThreadFolder {
                path: PathBuf::from(&folder.path),
                thread_branch: folder.thread_branch.clone().map(Into::into),
                link: folder.link.as_ref().map(|link| Link {
                    key: pull_request_key(&link.pull_request),
                    source: link_source(link.source),
                }),
                unlinked: folder.unlinked.iter().map(pull_request_key).collect(),
            })
            .collect::<Vec<_>>();
        if thread.folders != folders {
            for old in &thread.folders {
                if !folders.iter().any(|folder| folder.path == old.path) {
                    self.db_writes
                        .unbounded_send(DatabaseWrite::DeleteFolder(thread_id, old.path.clone()))
                        .log_err();
                }
            }
            for folder in &folders {
                self.db_writes
                    .unbounded_send(DatabaseWrite::SaveFolder(thread_id, folder.clone()))
                    .log_err();
                self.db_writes
                    .unbounded_send(DatabaseWrite::SaveUnlinked(
                        thread_id,
                        folder.path.clone(),
                        folder.unlinked.clone(),
                    ))
                    .log_err();
            }
            thread.folders = folders;
            self.sync_lookups(cx);
        }
        self.apply_host_watches(thread_id, &github.watches, cx);
        cx.notify();
    }

    /// The Host connection of a Host Thread. `None` for a Thread that
    /// doesn't run in a Host, and an error while Zed can't reach its Host.
    fn host_state(
        &self,
        thread_id: ThreadId,
        cx: &App,
    ) -> Option<Result<(Entity<HostConnectionState>, acp::SessionId)>> {
        let link = self.host_threads.get(&thread_id)?;
        Some(
            link.state
                .upgrade()
                .filter(|state| state.read(cx).is_connected())
                .map(|state| (state, link.session_id.clone()))
                .ok_or_else(|| anyhow!("Zed can't reach the remote's Host right now.")),
        )
    }

    /// Fails while a Host Thread's Host is out of reach, so changes by hand
    /// aren't lost.
    pub(super) fn ensure_host_reachable(&self, thread_id: ThreadId, cx: &App) -> Result<()> {
        match self.host_state(thread_id, cx) {
            Some(Err(error)) => Err(error),
            _ => Ok(()),
        }
    }

    /// Sends a Host Thread folder's link, as it is now, to its Host, which
    /// keeps a link set by hand over the others. `None` for any other
    /// Thread, or while its Host is out of reach.
    pub(super) fn send_link_to_host(
        &mut self,
        thread_id: ThreadId,
        folder: &Path,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<()>>> {
        let (state, session_id) = self.host_state(thread_id, cx)?.log_err()?;
        let folder = self.threads.get(&thread_id)?.folder(folder)?;
        let (pull_request, source) = match &folder.link {
            Some(link) => (
                Some(pull_request_ref(&link.key)),
                host_link_source(link.source),
            ),
            None => (None, host::LinkSource::Discovered),
        };
        let request = host::LinkPullRequestRequest {
            session_id,
            folder: folder.path.to_string_lossy().into_owned(),
            pull_request,
            source,
        };
        Some(state.update(cx, |state, cx| state.link_pull_request(request, cx)))
    }

    /// Saves a Thread folder whose link changed, and sends the link to the
    /// Thread's Host for a Thread that runs in one. Every link change goes
    /// through here, so none forgets the Host.
    pub(super) fn save_linked_folder(
        &mut self,
        thread_id: ThreadId,
        folder: &Path,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<()>>> {
        let saved = self
            .threads
            .get(&thread_id)
            .and_then(|thread| thread.folder(folder))
            .cloned()?;
        self.db_writes
            .unbounded_send(DatabaseWrite::SaveFolder(thread_id, saved))
            .log_err();
        self.send_link_to_host(thread_id, folder, cx)
    }

    pub(super) fn save_linked_folders(
        &mut self,
        changes: Vec<(ThreadId, PathBuf)>,
        cx: &mut Context<Self>,
    ) {
        for (thread_id, folder) in changes {
            if let Some(task) = self.save_linked_folder(thread_id, &folder, cx) {
                task.detach_and_log_err(cx);
            }
        }
    }

    pub(super) fn send_unlink_to_host(
        &mut self,
        thread_id: ThreadId,
        folder: &Path,
        key: &PullRequestKey,
        cx: &mut Context<Self>,
    ) {
        let Some((state, session_id)) = self
            .host_state(thread_id, cx)
            .and_then(|state| state.log_err())
        else {
            return;
        };
        let Some(folder) = self
            .threads
            .get(&thread_id)
            .and_then(|thread| thread.folder(folder))
        else {
            return;
        };
        let request = host::UnlinkPullRequestRequest {
            session_id,
            folder: folder.path.to_string_lossy().into_owned(),
            pull_request: pull_request_ref(key),
        };
        state
            .update(cx, |state, cx| state.unlink_pull_request(request, cx))
            .detach_and_log_err(cx);
    }

    /// Turns a Host Thread's Watch on or off on its Host. A stop reason
    /// keeps a stopped Watch, so every app shows why it stopped.
    pub(super) fn send_watch_to_host(
        &mut self,
        thread_id: ThreadId,
        key: &PullRequestKey,
        watching: bool,
        stop_reason: Option<&'static str>,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<()>>> {
        let (state, session_id) = self.host_state(thread_id, cx)?.log_err()?;
        let request = host::SetWatchRequest {
            session_id,
            pull_request: pull_request_ref(key),
            watching,
            stop_reason: stop_reason.map(str::to_string),
        };
        Some(state.update(cx, |state, cx| state.set_watch(request, cx)))
    }

    pub(super) fn send_wake_on_failed_checks_to_host(
        &mut self,
        thread_id: ThreadId,
        key: &PullRequestKey,
        wake: bool,
        cx: &mut Context<Self>,
    ) {
        let Some((state, session_id)) = self
            .host_state(thread_id, cx)
            .and_then(|state| state.log_err())
        else {
            return;
        };
        let request = host::SetWakeOnFailedChecksRequest {
            session_id,
            pull_request: pull_request_ref(key),
            wake,
        };
        state
            .update(cx, |state, cx| state.set_wake_on_failed_checks(request, cx))
            .detach_and_log_err(cx);
    }
}

pub(super) fn pull_request_key(pull_request: &host::PullRequestRef) -> PullRequestKey {
    PullRequestKey {
        repository: GitHubRepository::new(
            pull_request.host.clone(),
            pull_request.owner.clone(),
            pull_request.name.clone(),
        ),
        number: pull_request.number,
    }
}

pub(super) fn pull_request_ref(key: &PullRequestKey) -> host::PullRequestRef {
    host::PullRequestRef {
        host: key.repository.host.to_string(),
        owner: key.repository.owner.to_string(),
        name: key.repository.name.to_string(),
        number: key.number,
    }
}

fn link_source(source: host::LinkSource) -> LinkSource {
    match source {
        host::LinkSource::CreatedInZed => LinkSource::CreatedInZed,
        host::LinkSource::Discovered => LinkSource::Discovered,
        host::LinkSource::SetByHand => LinkSource::SetByHand,
    }
}

fn host_link_source(source: LinkSource) -> host::LinkSource {
    match source {
        LinkSource::CreatedInZed => host::LinkSource::CreatedInZed,
        LinkSource::Discovered => host::LinkSource::Discovered,
        LinkSource::SetByHand => host::LinkSource::SetByHand,
    }
}
