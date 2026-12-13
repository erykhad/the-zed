use std::collections::VecDeque;
use std::rc::Rc;

use collections::HashMap;

use agent_client_protocol::v2::schema as acp_v2;
use gpui::{Context, Entity, Subscription, TaskExt as _};
use language::Buffer;
use util::ResultExt as _;

use crate::{AcpThread, AcpThreadEvent, ForegroundActivity};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct QueueEntryId(usize);

/// A queued message's id in the queue the agent's side keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RemoteQueueId(pub u64);

impl QueueEntryId {
    /// Identifies the entry within its Thread's queue, for screens outside Zed that show it.
    pub fn to_u64(self) -> u64 {
        self.0 as u64
    }
}

#[derive(Clone)]
pub struct QueueEntry {
    pub id: QueueEntryId,
    pub content: Vec<acp_v2::ContentBlock>,
    pub tracked_buffers: Vec<Entity<Buffer>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProcessingState {
    AutoProcess,
    Paused,
    // Sending a message out of turn cancelled the current generation; we must
    // absorb the Stopped event from that cancellation before resuming
    // auto-processing, otherwise the queue would double-send.
    AbsorbingCancel,
}

/// Holds follow-up messages sent while the agent is generating, along with
/// the state machine that decides when they're auto-sent.
pub struct MessageQueue {
    entries: VecDeque<QueueEntry>,
    processing_state: ProcessingState,
    can_fast_track: bool,
    next_id: usize,
    /// Bumped by every change, so the Thread emits an event only when something changed.
    revision: usize,
    /// Shared with each view that sends this queue's messages itself.
    drivers: Rc<()>,
    /// Set when the agent's side keeps this queue and sends its messages, as a Host does for the
    /// Threads Zed Attaches to. This queue then mirrors that one, and changes made here go there.
    remote: Option<RemoteQueue>,
}

#[derive(Default)]
struct RemoteQueue {
    ids: HashMap<QueueEntryId, RemoteQueueId>,
    changes: Vec<RemoteQueueChange>,
}

/// A change made in Zed to a queue the agent's side keeps, to send there with
/// [`crate::AgentConnection::change_message_queue`].
#[derive(Clone, Debug, PartialEq)]
pub enum RemoteQueueChange {
    /// `entry` shows in the queue until the message is sent.
    Add {
        entry: QueueEntryId,
        content: Vec<acp_v2::ContentBlock>,
    },
    Edit {
        id: RemoteQueueId,
        content: Vec<acp_v2::ContentBlock>,
    },
    Remove {
        id: RemoteQueueId,
    },
}

impl Default for MessageQueue {
    fn default() -> Self {
        Self {
            entries: VecDeque::new(),
            processing_state: ProcessingState::AutoProcess,
            can_fast_track: false,
            next_id: 0,
            revision: 0,
            drivers: Rc::new(()),
            remote: None,
        }
    }
}

impl MessageQueue {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn first(&self) -> Option<&QueueEntry> {
        self.entries.front()
    }

    pub fn first_id(&self) -> Option<QueueEntryId> {
        self.entries.front().map(|entry| entry.id)
    }

    pub fn last_id(&self) -> Option<QueueEntryId> {
        self.entries.back().map(|entry| entry.id)
    }

    pub fn is_paused(&self) -> bool {
        self.processing_state == ProcessingState::Paused
    }

    pub fn iter(&self) -> impl Iterator<Item = &QueueEntry> {
        self.entries.iter()
    }

    pub fn can_fast_track(&self) -> bool {
        self.can_fast_track && !self.entries.is_empty()
    }

    pub fn entry_by_id(&self, id: QueueEntryId) -> Option<&QueueEntry> {
        self.entries.iter().find(|entry| entry.id == id)
    }

    /// Queuing a message is active engagement, so it also resumes
    /// auto-processing if the queue was paused.
    pub fn enqueue(
        &mut self,
        content: Vec<acp_v2::ContentBlock>,
        tracked_buffers: Vec<Entity<Buffer>>,
    ) -> QueueEntryId {
        let id = QueueEntryId(self.next_id);
        self.next_id += 1;
        self.note_added(id, &content);
        self.entries.push_back(QueueEntry {
            id,
            content,
            tracked_buffers,
        });
        self.processing_state = ProcessingState::AutoProcess;
        self.can_fast_track = true;
        self.revision += 1;
        id
    }

    /// Puts a message at the front of the queue, such as the rest of a message whose built-in
    /// command runs now, so that it goes out when the current turn ends.
    pub(crate) fn enqueue_next(
        &mut self,
        content: Vec<acp_v2::ContentBlock>,
        tracked_buffers: Vec<Entity<Buffer>>,
    ) -> QueueEntryId {
        let id = QueueEntryId(self.next_id);
        self.next_id += 1;
        self.note_added(id, &content);
        self.entries.push_front(QueueEntry {
            id,
            content,
            tracked_buffers,
        });
        // Leaves a cancellation being absorbed alone, or the absorbed Stopped would send it.
        if self.processing_state == ProcessingState::Paused {
            self.processing_state = ProcessingState::AutoProcess;
        }
        self.revision += 1;
        id
    }

    pub fn set_content(
        &mut self,
        id: QueueEntryId,
        content: Vec<acp_v2::ContentBlock>,
        tracked_buffers: Vec<Entity<Buffer>>,
    ) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == id)
            && (entry.content != content || entry.tracked_buffers != tracked_buffers)
        {
            if let Some(remote) = &mut self.remote
                && let Some(remote_id) = remote.ids.get(&id)
            {
                remote.changes.push(RemoteQueueChange::Edit {
                    id: *remote_id,
                    content: content.clone(),
                });
            }
            entry.content = content;
            entry.tracked_buffers = tracked_buffers;
            self.revision += 1;
        }
    }

    pub fn remove(&mut self, id: QueueEntryId) -> Option<QueueEntry> {
        let index = self.entries.iter().position(|entry| entry.id == id)?;
        self.revision += 1;
        self.note_removed(id);
        self.entries.remove(index)
    }

    pub fn restore_after_failed_send(&mut self, entry: QueueEntry) {
        self.note_added(entry.id, &entry.content);
        let index = self
            .entries
            .iter()
            .position(|queued| queued.id.0 > entry.id.0)
            .unwrap_or(self.entries.len());
        self.entries.insert(index, entry);
        self.revision += 1;
        self.pause();
    }

    pub fn clear(&mut self) {
        if !self.entries.is_empty() || self.can_fast_track {
            for id in self
                .entries
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>()
            {
                self.note_removed(id);
            }
            self.entries.clear();
            self.can_fast_track = false;
            self.revision += 1;
        }
    }

    /// Pops the front entry if a fast-track send is allowed (the user just
    /// queued a message and pressed Enter on an empty main editor).
    ///
    /// This works even when paused — pressing Enter is an explicit user
    /// action, distinct from auto-processing. If a generation is in flight,
    /// the dispatch will cancel it, so we must absorb that cancellation's
    /// Stopped event to avoid double-sending the next entry.
    pub fn try_fast_track(&mut self, is_generating: bool) -> Option<QueueEntry> {
        if !self.can_fast_track {
            return None;
        }
        self.can_fast_track = false;
        self.revision += 1;
        let entry = self.entries.pop_front()?;
        self.note_removed(entry.id);
        self.processing_state = if is_generating {
            ProcessingState::AbsorbingCancel
        } else {
            ProcessingState::AutoProcess
        };
        Some(entry)
    }

    /// Handles a generation Stopped event, returning the entry to auto-send,
    /// if any.
    pub fn auto_send_candidate(&self, is_first_editor_focused: bool) -> Option<&QueueEntry> {
        if self.remote.is_some() {
            return None;
        }
        if matches!(self.processing_state, ProcessingState::AutoProcess) && !is_first_editor_focused
        {
            self.entries.front()
        } else {
            None
        }
    }

    pub fn on_generation_stopped(&mut self, is_first_editor_focused: bool) -> Option<QueueEntry> {
        if self.remote.is_some() {
            return None;
        }
        match self.processing_state {
            ProcessingState::AbsorbingCancel => {
                // This Stopped event came from a cancellation we initiated
                // ourselves (e.g. "Send Now"); swallow it and resume.
                self.resume();
                None
            }
            ProcessingState::Paused => None,
            ProcessingState::AutoProcess => {
                // Don't auto-send while the user is editing the next message.
                if self.auto_send_candidate(is_first_editor_focused).is_some() {
                    self.revision += 1;
                    let entry = self.entries.pop_front()?;
                    self.note_removed(entry.id);
                    Some(entry)
                } else {
                    None
                }
            }
        }
    }

    /// Removes an entry for an explicit "Send Now". If a generation is in
    /// flight, the dispatch will cancel it, so we must absorb that
    /// cancellation's Stopped event.
    pub fn send_now(&mut self, id: QueueEntryId, is_generating: bool) -> Option<QueueEntry> {
        let entry = self.remove(id)?;
        if is_generating {
            self.processing_state = ProcessingState::AbsorbingCancel;
        }
        Some(entry)
    }

    /// Called when the user stops generation; queued messages stay put until
    /// the user re-engages.
    pub fn pause(&mut self) {
        if self.processing_state != ProcessingState::Paused {
            self.processing_state = ProcessingState::Paused;
            self.revision += 1;
        }
    }

    /// Called when the user sends a new message, re-enabling auto-processing.
    /// This is what un-freezes the queue after a manual stop.
    pub fn resume(&mut self) {
        if self.processing_state != ProcessingState::AutoProcess {
            self.processing_state = ProcessingState::AutoProcess;
            self.revision += 1;
        }
    }

    /// Whether queued messages will go out without anyone asking, so the Thread isn't idle yet.
    fn will_send(&self) -> bool {
        self.remote.is_none()
            && !self.entries.is_empty()
            && self.processing_state != ProcessingState::Paused
    }

    /// Makes this queue mirror one the agent's side keeps and sends, see
    /// [`MessageQueue::mirror_remote`].
    pub fn keep_remotely(&mut self) {
        if self.remote.is_none() {
            self.remote = Some(RemoteQueue::default());
            self.revision += 1;
        }
    }

    pub fn is_kept_remotely(&self) -> bool {
        self.remote.is_some()
    }

    /// Shows the messages of the queue the agent's side keeps, by their ids there. Messages
    /// added here that it hasn't taken yet stay at the end.
    pub fn mirror_remote(
        &mut self,
        messages: impl IntoIterator<Item = (RemoteQueueId, Vec<acp_v2::ContentBlock>)>,
        paused: bool,
    ) {
        self.keep_remotely();
        let Some(remote) = &mut self.remote else {
            return;
        };
        let local_ids = remote
            .ids
            .iter()
            .map(|(local_id, remote_id)| (*remote_id, *local_id))
            .collect::<HashMap<_, _>>();
        let mut previous = std::mem::take(&mut self.entries)
            .into_iter()
            .map(|entry| (entry.id, entry))
            .collect::<HashMap<_, _>>();
        let mut ids = HashMap::default();
        for (remote_id, content) in messages {
            let id = local_ids.get(&remote_id).copied().unwrap_or_else(|| {
                let id = QueueEntryId(self.next_id);
                self.next_id += 1;
                id
            });
            let tracked_buffers = previous
                .remove(&id)
                .map(|entry| entry.tracked_buffers)
                .unwrap_or_default();
            ids.insert(id, remote_id);
            self.entries.push_back(QueueEntry {
                id,
                content,
                tracked_buffers,
            });
        }
        let mut unconfirmed = previous
            .into_values()
            .filter(|entry| !remote.ids.contains_key(&entry.id))
            .collect::<Vec<_>>();
        unconfirmed.sort_by_key(|entry| entry.id.0);
        self.entries.extend(unconfirmed);
        remote.ids = ids;
        self.processing_state = if paused {
            ProcessingState::Paused
        } else {
            ProcessingState::AutoProcess
        };
        self.revision += 1;
    }

    /// Drops a message added here once the agent's side answered for it: by then the mirrored
    /// queue shows it by its id there, or it was sent.
    pub fn forget_unconfirmed(&mut self, id: QueueEntryId) {
        if self
            .remote
            .as_ref()
            .is_some_and(|remote| !remote.ids.contains_key(&id))
        {
            self.remove(id);
        }
    }

    pub fn take_remote_changes(&mut self) -> Vec<RemoteQueueChange> {
        self.remote
            .as_mut()
            .map(|remote| std::mem::take(&mut remote.changes))
            .unwrap_or_default()
    }

    fn note_added(&mut self, id: QueueEntryId, content: &[acp_v2::ContentBlock]) {
        if let Some(remote) = &mut self.remote {
            remote.changes.push(RemoteQueueChange::Add {
                entry: id,
                content: content.to_vec(),
            });
        }
    }

    fn note_removed(&mut self, id: QueueEntryId) {
        if let Some(remote) = &mut self.remote
            && let Some(remote_id) = remote.ids.remove(&id)
        {
            remote
                .changes
                .push(RemoteQueueChange::Remove { id: remote_id });
        }
    }

    fn is_driven(&self) -> bool {
        Rc::strong_count(&self.drivers) > 1
    }
}

impl AcpThread {
    pub fn message_queue(&self) -> &MessageQueue {
        &self.message_queue
    }

    /// Changes the queue, emitting [`AcpThreadEvent::MessageQueueUpdated`] if anything changed.
    pub fn update_message_queue<R>(
        &mut self,
        cx: &mut Context<Self>,
        update: impl FnOnce(&mut MessageQueue) -> R,
    ) -> R {
        let revision = self.message_queue.revision;
        let result = update(&mut self.message_queue);
        for change in self.message_queue.take_remote_changes() {
            self.send_remote_queue_change(change, cx);
        }
        if self.message_queue.revision != revision {
            cx.emit(AcpThreadEvent::MessageQueueUpdated);
            cx.notify();
        }
        result
    }

    fn send_remote_queue_change(&mut self, change: RemoteQueueChange, cx: &mut Context<Self>) {
        let added = match &change {
            RemoteQueueChange::Add { entry, .. } => Some(*entry),
            RemoteQueueChange::Edit { .. } | RemoteQueueChange::Remove { .. } => None,
        };
        let sent = self
            .connection()
            .clone()
            .change_message_queue(self.session_id(), change, cx);
        cx.spawn(async move |thread, cx| {
            let result = sent.await;
            if let Some(entry) = added {
                thread.update(cx, |thread, cx| {
                    thread.update_message_queue(cx, |queue| queue.forget_unconfirmed(entry))
                })?;
            }
            result
        })
        .detach_and_log_err(cx);
    }

    /// For a view that sends queued messages itself when a turn ends. While the returned
    /// subscription is alive the Thread leaves that to the view, and otherwise sends them itself.
    pub fn drive_message_queue(&self) -> Subscription {
        let driver = self.message_queue.drivers.clone();
        Subscription::new(move || drop(driver))
    }

    pub(crate) fn has_queued_messages_to_send(&self) -> bool {
        self.message_queue.will_send()
    }

    pub(crate) fn handle_turn_end_for_message_queue(
        &mut self,
        event: &AcpThreadEvent,
        cx: &mut Context<Self>,
    ) {
        if let AcpThreadEvent::Stopped {
            activity_generation,
            stop_reason,
        } = event
        {
            if *activity_generation != self.activity_generation()
                || self.foreground_activity() != ForegroundActivity::Idle
            {
                return;
            }
            if self.uses_reported_activity()
                && matches!(
                    stop_reason,
                    Some(
                        acp_v2::StopReason::MaxTokens
                            | acp_v2::StopReason::Refusal
                            | acp_v2::StopReason::Error(_)
                    )
                )
            {
                self.update_message_queue(cx, MessageQueue::pause);
                return;
            }
        }
        if self.parent_session_id().is_some()
            || self.message_queue.is_driven()
            || self.foreground_activity() != ForegroundActivity::Idle
        {
            return;
        }
        if let Some(entry) = self.message_queue.auto_send_candidate(false)
            && self
                .validate_prompt_content(&entry.content)
                .log_err()
                .is_none()
        {
            self.update_message_queue(cx, MessageQueue::pause);
        }
        if let Some(entry) =
            self.update_message_queue(cx, |queue| queue.on_generation_stopped(false))
        {
            self.send_queued_message(entry, cx);
        }
    }

    fn send_queued_message(&mut self, entry: QueueEntry, cx: &mut Context<Self>) {
        let cancelled = self.cancel(cx);
        // Nothing may hold this Thread while it looks idle until the message is submitted.
        let thread = cx.entity();
        cx.spawn(async move |_, cx| {
            if let Err(error) = cancelled.await {
                thread.update(cx, |thread, cx| {
                    thread.update_message_queue(cx, |queue| queue.restore_after_failed_send(entry))
                });
                return Err(error);
            }
            let submission = thread.update(cx, |thread, cx| {
                thread.action_log().update(cx, |action_log, cx| {
                    for buffer in entry.tracked_buffers {
                        action_log.buffer_read(buffer, cx);
                    }
                });
                thread.send_message(entry.content, cx)
            });
            drop(thread);
            submission.await?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::rc::Rc;

    use agent_client_protocol::v1::schema as acp_v1;
    use gpui::TestAppContext;
    use project::{FakeFs, Project};
    use settings::SettingsStore;
    use util::{path, path_list::PathList};

    use super::*;
    use crate::{AgentConnection as _, AgentThreadEntry, StubAgentConnection, ThreadStatus};

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
    }

    async fn start_thread(cx: &mut TestAppContext) -> (Entity<AcpThread>, Rc<StubAgentConnection>) {
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let connection = Rc::new(StubAgentConnection::new());
        let thread = cx
            .update(|cx| {
                connection.clone().new_session(
                    project,
                    PathList::new(&[Path::new(path!("/test"))]),
                    cx,
                )
            })
            .await
            .expect("the session should start");
        (thread, connection)
    }

    fn send(thread: &Entity<AcpThread>, text: &str, cx: &mut TestAppContext) {
        // The Thread settles the submission even when nobody awaits it.
        drop(thread.update(cx, |thread, cx| thread.send(vec![text.into()], cx)));
        cx.run_until_parked();
    }

    fn enqueue(thread: &Entity<AcpThread>, text: &str, cx: &mut TestAppContext) {
        thread.update(cx, |thread, cx| {
            thread.update_message_queue(cx, |queue| queue.enqueue(vec![text.into()], Vec::new()))
        });
    }

    fn end_turn(
        thread: &Entity<AcpThread>,
        connection: &StubAgentConnection,
        cx: &mut TestAppContext,
    ) {
        let session_id = thread.read_with(cx, |thread, _| thread.session_id().clone());
        connection.end_turn(session_id, acp_v1::StopReason::EndTurn);
        cx.run_until_parked();
    }

    fn sent_messages(thread: &Entity<AcpThread>, cx: &TestAppContext) -> Vec<String> {
        thread.read_with(cx, |thread, _| {
            thread
                .entries()
                .iter()
                .filter_map(|entry| match entry {
                    AgentThreadEntry::UserMessage(message) => Some(
                        message
                            .content
                            .source_blocks()
                            .iter()
                            .filter_map(|block| match block {
                                acp_v2::ContentBlock::Text(text) => Some(text.text.clone()),
                                _ => None,
                            })
                            .collect::<String>(),
                    ),
                    _ => None,
                })
                .collect()
        })
    }

    fn queued_messages(thread: &Entity<AcpThread>, cx: &TestAppContext) -> Vec<String> {
        thread.read_with(cx, |thread, _| {
            thread
                .message_queue()
                .iter()
                .map(|entry| match entry.content.as_slice() {
                    [acp_v2::ContentBlock::Text(text)] => text.text.clone(),
                    _ => panic!("expected a text message"),
                })
                .collect()
        })
    }

    #[gpui::test]
    async fn test_queued_messages_go_out_in_order_when_turns_end_without_a_view(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (thread, connection) = start_thread(cx).await;
        send(&thread, "first", cx);
        enqueue(&thread, "second", cx);
        enqueue(&thread, "third", cx);

        end_turn(&thread, &connection, cx);
        assert_eq!(sent_messages(&thread, cx), ["first", "second"]);
        assert_eq!(queued_messages(&thread, cx), ["third"]);
        thread.read_with(cx, |thread, _| {
            assert_eq!(thread.status(), ThreadStatus::Generating);
        });

        end_turn(&thread, &connection, cx);
        assert_eq!(sent_messages(&thread, cx), ["first", "second", "third"]);
        assert!(queued_messages(&thread, cx).is_empty());

        end_turn(&thread, &connection, cx);
        thread.read_with(cx, |thread, _| {
            assert_eq!(thread.status(), ThreadStatus::Idle);
            assert!(thread.is_idle_for_retention());
        });
    }

    #[gpui::test]
    async fn test_a_queued_built_in_command_runs_bare_and_its_rest_goes_next(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (thread, connection) = start_thread(cx).await;
        thread.update(cx, |thread, cx| {
            thread.update_available_commands(
                vec![acp_v2::AvailableCommand::Command(
                    acp_v2::Command::new("compact", "").meta(crate::meta_with_command_category(
                        crate::CommandCategory::Native,
                    )),
                )],
                cx,
            )
        });
        send(&thread, "first", cx);
        enqueue(&thread, "/compact then add tests", cx);
        enqueue(&thread, "third", cx);

        end_turn(&thread, &connection, cx);
        assert_eq!(
            sent_messages(&thread, cx),
            ["first"],
            "the command shouldn't show as a message"
        );
        assert_eq!(queued_messages(&thread, cx), ["then add tests", "third"]);

        end_turn(&thread, &connection, cx);
        assert_eq!(sent_messages(&thread, cx), ["first", "then add tests"]);
        assert_eq!(queued_messages(&thread, cx), ["third"]);
    }

    #[gpui::test]
    async fn test_a_thread_with_messages_to_send_is_not_idle(cx: &mut TestAppContext) {
        init_test(cx);
        let (thread, connection) = start_thread(cx).await;
        send(&thread, "first", cx);
        enqueue(&thread, "second", cx);
        let _driver = thread.read_with(cx, |thread, _| thread.drive_message_queue());

        end_turn(&thread, &connection, cx);

        thread.read_with(cx, |thread, _| {
            assert_eq!(thread.status(), ThreadStatus::Idle);
            assert!(!thread.is_idle_for_retention());
        });
        thread.update(cx, |thread, cx| {
            thread.update_message_queue(cx, MessageQueue::pause)
        });
        thread.read_with(cx, |thread, _| {
            assert!(thread.is_idle_for_retention());
        });
    }

    #[gpui::test]
    async fn test_a_driving_view_sends_queued_messages_instead_of_the_thread(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (thread, connection) = start_thread(cx).await;
        send(&thread, "first", cx);
        enqueue(&thread, "second", cx);
        let driver = thread.read_with(cx, |thread, _| thread.drive_message_queue());

        end_turn(&thread, &connection, cx);
        assert_eq!(sent_messages(&thread, cx), ["first"]);
        assert_eq!(queued_messages(&thread, cx), ["second"]);

        drop(driver);
        send(&thread, "interjection", cx);
        end_turn(&thread, &connection, cx);
        assert_eq!(
            sent_messages(&thread, cx),
            ["first", "interjection", "second"]
        );
    }

    #[gpui::test]
    async fn test_queue_changes_are_observable_without_a_view(cx: &mut TestAppContext) {
        init_test(cx);
        let (thread, connection) = start_thread(cx).await;
        let updates = Rc::new(std::cell::RefCell::new(Vec::new()));
        let _subscription = cx.update(|cx| {
            let updates = updates.clone();
            cx.subscribe(&thread, move |thread, event: &AcpThreadEvent, cx| {
                if let AcpThreadEvent::MessageQueueUpdated = event {
                    let queued = thread
                        .read(cx)
                        .message_queue()
                        .iter()
                        .map(|entry| entry.content.clone())
                        .collect::<Vec<_>>();
                    updates.borrow_mut().push(queued);
                }
            })
        });
        let text = |text: &str| vec![acp_v2::ContentBlock::from(text)];

        send(&thread, "first", cx);
        enqueue(&thread, "second", cx);
        enqueue(&thread, "third", cx);
        thread.update(cx, |thread, cx| {
            // Resuming a queue that isn't paused changes nothing.
            thread.update_message_queue(cx, MessageQueue::resume)
        });
        cx.run_until_parked();
        assert_eq!(
            updates.take(),
            [vec![text("second")], vec![text("second"), text("third")]]
        );

        end_turn(&thread, &connection, cx);
        assert_eq!(updates.take(), [vec![text("third")]]);

        let third = thread.read_with(cx, |thread, _| {
            thread.message_queue().first_id().expect("third is queued")
        });
        thread.update(cx, |thread, cx| {
            thread.update_message_queue(cx, |queue| queue.remove(third))
        });
        cx.run_until_parked();
        assert_eq!(updates.take(), [Vec::<Vec<acp_v2::ContentBlock>>::new()]);
    }
}
