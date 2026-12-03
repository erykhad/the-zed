//! One Paired Device's sessions: the Threads it has loaded, kept in sync with it live.

use acp_thread::{AcpThread, AcpThreadEvent};
use action_log::DiffStats;
use agent_client_protocol::v1::schema as acp;
use agent_ui::{HostThreads, ThreadId};
use collections::HashMap;
use gpui::{App, Context, Entity, Subscription};
use project::{File, ProjectPath};
use util::ResultExt as _;

use crate::{
    acp_endpoint::{
        ChangedFile, ChangedFilesRequest, ChangedFilesResponse, DeviceConnectionTo, DeviceRequest,
        ThreadStatusNotification,
    },
    thread_mirror::ThreadMirror,
    threads::{OpenThreadError, OpenedThread, ThreadDirectory, ThreadDirectoryEvent, session_id},
};

pub(crate) struct DeviceSessions {
    connection: DeviceConnectionTo,
    directory: Entity<ThreadDirectory>,
    open_sessions: HashMap<ThreadId, OpenSession>,
    _directory_subscription: Subscription,
}

struct OpenSession {
    thread: Entity<AcpThread>,
    mirror: ThreadMirror,
    _subscription: Subscription,
}

impl DeviceSessions {
    pub(crate) fn new(
        connection: DeviceConnectionTo,
        directory: Entity<ThreadDirectory>,
        cx: &mut Context<Self>,
    ) -> Self {
        let directory_subscription = cx.subscribe(&directory, |this, _, event, _| match event {
            ThreadDirectoryEvent::StatusChanged { thread_id, status } => {
                this.connection
                    .send_notification(ThreadStatusNotification {
                        session_id: session_id(*thread_id),
                        status: *status,
                    })
                    .log_err();
            }
        });
        cx.on_release(|this, cx| {
            let thread_ids = this.open_sessions.keys().copied().collect::<Vec<_>>();
            close_for_device(thread_ids, cx);
        })
        .detach();
        Self {
            connection,
            directory,
            open_sessions: HashMap::default(),
            _directory_subscription: directory_subscription,
        }
    }

    pub(crate) fn handle_request(&mut self, request: DeviceRequest, cx: &mut Context<Self>) {
        match request {
            DeviceRequest::ListSessions(request, responder) => {
                let sessions = self
                    .directory
                    .read(cx)
                    .list_sessions(request.cwd.as_deref(), cx);
                responder
                    .respond(acp::ListSessionsResponse::new(sessions))
                    .log_err();
            }
            DeviceRequest::LoadSession(request, responder) => {
                let Some(thread_id) = self.directory.read(cx).thread_id(&request.session_id, cx)
                else {
                    responder
                        .respond_with_error(OpenThreadError::NotFound.to_rpc_error())
                        .log_err();
                    return;
                };
                let open = self
                    .directory
                    .update(cx, |directory, cx| directory.open_thread(thread_id, cx));
                cx.spawn(async move |this, cx| {
                    let result = open.await;
                    this.update(cx, |this, cx| match result {
                        Ok(opened) => {
                            this.attach(thread_id, opened, cx);
                            responder.respond(acp::LoadSessionResponse::new()).log_err();
                        }
                        Err(error) => {
                            responder.respond_with_error(error.to_rpc_error()).log_err();
                        }
                    })
                    .ok();
                })
                .detach();
            }
            DeviceRequest::CloseSession(request, responder) => {
                if let Some(thread_id) = self.directory.read(cx).thread_id(&request.session_id, cx)
                    && self.open_sessions.remove(&thread_id).is_some()
                {
                    close_for_device(vec![thread_id], cx);
                }
                responder
                    .respond(acp::CloseSessionResponse::new())
                    .log_err();
            }
            DeviceRequest::ChangedFiles(request, responder) => {
                match self.changed_files(&request, cx) {
                    Ok(files) => responder.respond(ChangedFilesResponse { files }).log_err(),
                    Err(error) => responder.respond_with_error(error.to_rpc_error()).log_err(),
                };
            }
        }
    }

    /// Starts sending the Thread's updates to the device, after replaying its history.
    fn attach(&mut self, thread_id: ThreadId, opened: OpenedThread, cx: &mut Context<Self>) {
        let OpenedThread {
            agent,
            thread,
            connection_store: _connection_store,
        } = opened;
        let session_id = session_id(thread_id);

        if let Some(open_session) = self.open_sessions.get_mut(&thread_id) {
            // Loading a session the device already has open replays it again, for example
            // after the device lost its copy.
            let updates = open_session.mirror.replay(open_session.thread.read(cx), cx);
            self.send_updates(&session_id, updates);
            return;
        }

        let held = HostThreads::global(cx).update(cx, |host_threads, cx| {
            host_threads.open_for_device(thread_id, agent, thread.clone(), cx)
        });
        if !held {
            log::error!("the Host couldn't hold Thread {thread_id:?} for a Paired Device");
        }

        let mut mirror = ThreadMirror::default();
        let updates = mirror.replay(thread.read(cx), cx);
        self.send_updates(&session_id, updates);
        if let Some(title) = thread.read(cx).title() {
            self.send_title(&session_id, title.to_string());
        }

        let subscription = cx.subscribe(&thread, move |this, thread, event, cx| {
            this.thread_event(thread_id, &thread, event, cx);
        });
        self.open_sessions.insert(
            thread_id,
            OpenSession {
                thread,
                mirror,
                _subscription: subscription,
            },
        );
    }

    fn thread_event(
        &mut self,
        thread_id: ThreadId,
        thread: &Entity<AcpThread>,
        event: &AcpThreadEvent,
        cx: &mut Context<Self>,
    ) {
        let Some(open_session) = self.open_sessions.get_mut(&thread_id) else {
            return;
        };
        let session_id = session_id(thread_id);
        let updates = match event {
            AcpThreadEvent::NewEntry => {
                let thread = thread.read(cx);
                let Some(index) = thread.entries().len().checked_sub(1) else {
                    return;
                };
                open_session.mirror.entry_updated(thread, index, cx)
            }
            AcpThreadEvent::EntryUpdated(index) => {
                open_session
                    .mirror
                    .entry_updated(thread.read(cx), *index, cx)
            }
            AcpThreadEvent::EntriesRemoved(range) => {
                open_session.mirror.entries_removed(range.clone());
                return;
            }
            AcpThreadEvent::TitleUpdated => {
                if let Some(title) = thread.read(cx).title() {
                    self.send_title(&session_id, title.to_string());
                }
                return;
            }
            _ => return,
        };
        self.send_updates(&session_id, updates);
    }

    fn send_updates(&self, session_id: &acp::SessionId, updates: Vec<acp::SessionUpdate>) {
        for update in updates {
            self.connection
                .send_notification(acp::SessionNotification::new(session_id.clone(), update))
                .log_err();
        }
    }

    fn send_title(&self, session_id: &acp::SessionId, title: String) {
        self.send_updates(
            session_id,
            vec![acp::SessionUpdate::SessionInfoUpdate(
                acp::SessionInfoUpdate::new().title(title),
            )],
        );
    }

    fn changed_files(
        &self,
        request: &ChangedFilesRequest,
        cx: &App,
    ) -> Result<Vec<ChangedFile>, OpenThreadError> {
        let directory = self.directory.read(cx);
        let thread_id = directory
            .thread_id(&request.session_id, cx)
            .ok_or(OpenThreadError::NotFound)?;
        let thread = self
            .open_sessions
            .get(&thread_id)
            .map(|open_session| open_session.thread.clone())
            .or_else(|| directory.live_thread_by_id(thread_id, cx));
        // Edits are tracked only while a Thread is loaded, so one that isn't has changed
        // nothing anyone still has to review.
        let Some(thread) = thread else {
            return Ok(Vec::new());
        };
        let thread = thread.read(cx);
        let project = thread.project().read(cx);
        let mut files = thread
            .action_log()
            .read(cx)
            .changed_buffers(cx)
            .filter_map(|(buffer, diff)| {
                let file = File::from_dyn(buffer.read(cx).file())?;
                let project_path = ProjectPath {
                    worktree_id: file.worktree_id(cx),
                    path: file.path.clone(),
                };
                let path = project.absolute_path(&project_path, cx)?;
                let DiffStats {
                    lines_added,
                    lines_removed,
                } = DiffStats::single_file(diff.read(cx));
                Some(ChangedFile {
                    path,
                    lines_added,
                    lines_removed,
                })
            })
            .collect::<Vec<_>>();
        files.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(files)
    }
}

fn close_for_device(thread_ids: Vec<ThreadId>, cx: &mut App) {
    let Some(host_threads) = HostThreads::try_global(cx) else {
        return;
    };
    host_threads.update(cx, |host_threads, cx| {
        for thread_id in thread_ids {
            host_threads.close_for_device(thread_id, cx);
        }
    });
}
