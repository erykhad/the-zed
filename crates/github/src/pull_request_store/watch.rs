//! The **Watch**: polls a pull request held by one Thread and sends that
//! Thread's agent an automatic message when new comments arrive in its
//! Review Conversations, and, if asked, when checks fail.

use std::rc::Rc;
use std::time::{Duration, Instant};

use acp_thread::{AcpThread, ThreadStatus};
use agent_client_protocol::v2::schema as acp_v2;
use agent_servers::HostConnectionState;
use agent_ui::HostThreads;
use agent_ui::ThreadId;
use agent_ui::thread_metadata_store::ThreadMetadataStore;
use anyhow::{Context as _, Result, anyhow};
use chrono::{DateTime, Utc};
use collections::HashSet;
use gpui::{App, Context, Entity, Global, SharedString, Task, TaskExt as _};
use host::{WatchEvent, WatchWakeUpOutcome, WatchWakeUpResponse};
use util::ResultExt as _;

use super::{DatabaseWrite, PullRequestStore};
use crate::checks::{Check, FixChecks, PullRequestChecks, watch_checks_message};
use crate::persistence::{ReportedChecks, WatchRecord};
use crate::pull_request::{
    PullRequestDiscussion, PullRequestKey, PullRequestState, WatchStarted, WatchStatus,
    WatchStopReason,
};
use crate::send_to_agent::{NewComment, WatchedConversation, watch_message};

const WATCH_POLL_INTERVAL: Duration = Duration::from_secs(2 * 60);
const MAX_FAILED_POLLS: u32 = 8;
const WAKE_LIMIT: u32 = 10;

/// Loads a Thread that isn't loaded anywhere, so a Watch message can reach
/// it. Set by the UI, which knows where Threads open.
pub struct WatchThreadLoader(pub Rc<dyn Fn(ThreadId, &mut App)>);

impl Global for WatchThreadLoader {}

pub(super) struct Watch {
    record: WatchRecord,
    /// Loaded at startup and not read since.
    restored: bool,
    /// Comments the first read after startup found: they arrived while Zed
    /// was closed.
    arrived_while_closed: HashSet<SharedString>,
    failed_polls: u32,
    poll: Option<Task<()>>,
    timer: Option<Task<()>>,
    timer_deadline: Option<Instant>,
    pending: Option<PendingWake>,
    delivery: Option<Task<()>>,
    /// Events the Thread's Host says another app already woke it about,
    /// left out of the next message.
    handled_elsewhere: HashSet<WatchEvent>,
}

impl Watch {
    pub(super) fn restored(record: WatchRecord) -> Self {
        let mut watch = Self::new(record);
        watch.restored = true;
        watch
    }

    fn new(record: WatchRecord) -> Self {
        Self {
            record,
            restored: false,
            arrived_while_closed: HashSet::default(),
            failed_polls: 0,
            poll: None,
            timer: None,
            timer_deadline: None,
            pending: None,
            delivery: None,
            handled_elsewhere: HashSet::default(),
        }
    }

    fn is_active(&self) -> bool {
        self.record.stop_reason.is_none()
    }
}

/// A message waiting for its Thread, with the cursor it advances to once
/// the Thread accepts it.
struct PendingWake {
    message: String,
    /// What the message is about, so a Host wakes the Thread once per event.
    events: Vec<WatchEvent>,
    cursor: Cursor,
    /// The failed checks reported once the Thread accepts it.
    checks: Option<ReportedChecks>,
    load_requested: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct Cursor {
    seen_through: Option<DateTime<Utc>>,
    seen_comment_ids: Vec<SharedString>,
}

impl Cursor {
    fn of(record: &WatchRecord) -> Self {
        Self {
            seen_through: record.seen_through,
            seen_comment_ids: record.seen_comment_ids.clone(),
        }
    }

    fn is_new(&self, published_at: DateTime<Utc>, id: &SharedString) -> bool {
        match self.seen_through {
            None => true,
            Some(seen_through) => {
                published_at > seen_through
                    || (published_at == seen_through && !self.seen_comment_ids.contains(id))
            }
        }
    }

    /// The cursor once every comment in `published` was seen.
    fn advanced<'a>(
        &self,
        published: impl IntoIterator<Item = (DateTime<Utc>, &'a SharedString)>,
    ) -> Self {
        let mut cursor = self.clone();
        for (published_at, id) in published {
            match cursor.seen_through {
                Some(seen_through) if published_at < seen_through => {}
                Some(seen_through) if published_at == seen_through => {
                    if !cursor.seen_comment_ids.contains(id) {
                        cursor.seen_comment_ids.push(id.clone());
                    }
                }
                _ => {
                    cursor.seen_through = Some(published_at);
                    cursor.seen_comment_ids = vec![id.clone()];
                }
            }
        }
        cursor
    }
}

/// Every published comment in the Review Conversations. PR Comments never
/// count.
fn published_comments(
    discussion: &PullRequestDiscussion,
) -> impl Iterator<Item = (DateTime<Utc>, &SharedString)> {
    discussion
        .review_conversations
        .iter()
        .flat_map(|conversation| &conversation.comments)
        .filter_map(|comment| Some((comment.published_at?, &comment.id)))
}

/// The failed checks not reported yet, and what is reported once they are.
/// A new head commit reports every failure again.
fn new_failures(
    record: &WatchRecord,
    checks: &PullRequestChecks,
) -> Option<(ReportedChecks, Vec<Check>)> {
    let reported = record
        .reported_checks
        .as_ref()
        .filter(|reported| reported.head_sha == checks.head_sha);
    let new = checks
        .failed()
        .filter(|check| !reported.is_some_and(|reported| reported.failed.contains(&check.name)))
        .cloned()
        .collect::<Vec<_>>();
    if new.is_empty() {
        return None;
    }
    let mut failed = reported
        .map(|reported| reported.failed.clone())
        .unwrap_or_default();
    failed.extend(new.iter().map(|check| check.name.clone()));
    Some((
        ReportedChecks {
            head_sha: checks.head_sha.clone(),
            failed,
        },
        new,
    ))
}

enum PollOutcome {
    Open {
        discussion: PullRequestDiscussion,
        viewer: SharedString,
        /// Read only when the Watch wakes on failed checks.
        checks: Option<PullRequestChecks>,
    },
    Finished(PullRequestState),
}

impl PullRequestStore {
    /// The pull request's Watch, watching or stopped.
    pub fn watch_status(&self, key: &PullRequestKey) -> Option<WatchStatus> {
        self.watches.get(key).map(|watch| status(key, watch))
    }

    /// The Watches the Thread holds, watching or stopped, by pull request.
    pub fn thread_watches(&self, thread_id: ThreadId) -> Vec<WatchStatus> {
        let mut watches = self
            .watches
            .iter()
            .filter(|(_, watch)| watch.record.thread_id == thread_id)
            .map(|(key, watch)| status(key, watch))
            .collect::<Vec<_>>();
        watches.sort_by(|a, b| {
            (
                &a.key.repository.owner,
                &a.key.repository.name,
                a.key.number,
            )
                .cmp(&(
                    &b.key.repository.owner,
                    &b.key.repository.name,
                    b.key.number,
                ))
        });
        watches
    }

    /// Whether the Thread watches any pull request.
    pub fn is_watching(&self, thread_id: ThreadId) -> bool {
        self.watches
            .values()
            .any(|watch| watch.record.thread_id == thread_id && watch.is_active())
    }

    /// Automatic Watch messages the Thread got since the developer last sent one.
    pub fn watch_wakes(&self, thread_id: ThreadId) -> u32 {
        self.watch_wakes.get(&thread_id).copied().unwrap_or(0)
    }

    pub(super) fn watches_pull_request(&self, key: &PullRequestKey) -> bool {
        self.watches.get(key).is_some_and(Watch::is_active)
    }

    /// Turns on the Watch of one of the Thread's Linked Pull Requests. What
    /// is on the pull request now counts as seen. A Watch another Thread
    /// held moves to this one.
    pub fn watch_pull_request(
        &mut self,
        thread_id: ThreadId,
        key: &PullRequestKey,
        cx: &mut Context<Self>,
    ) -> Task<Result<WatchStarted>> {
        if !self.enabled {
            return Task::ready(Err(anyhow!("The GitHub integration is turned off.")));
        }
        let is_linked = self.threads.get(&thread_id).is_some_and(|thread| {
            !thread.metadata.archived
                && thread
                    .folders
                    .iter()
                    .any(|folder| folder.link.as_ref().is_some_and(|link| link.key == *key))
        });
        if !is_linked {
            return Task::ready(Err(anyhow!(
                "{}/{}#{} isn't linked to this Thread.",
                key.repository.owner,
                key.repository.name,
                key.number
            )));
        }
        if let Err(error) = self.ensure_host_reachable(thread_id, cx) {
            return Task::ready(Err(error));
        }
        let client = self.client.clone();
        let key = key.clone();
        cx.spawn(async move |this, cx| {
            let host = key.repository.host.clone();
            let token = client
                .token(&host, cx)
                .await
                .with_context(|| format!("Zed has no GitHub token for {host}."))?;
            let discussion = client.discussion(&key, &token).await.with_context(|| {
                format!(
                    "Couldn't read the Review Conversations of {}/{}#{}",
                    key.repository.owner, key.repository.name, key.number
                )
            })?;
            let (started, sent_to_host) = this.update(cx, |this, cx| {
                let empty = Cursor {
                    seen_through: None,
                    seen_comment_ids: Vec::new(),
                };
                let cursor = empty.advanced(published_comments(&discussion));
                let moved_from = this
                    .watches
                    .get(&key)
                    .filter(|watch| watch.is_active() && watch.record.thread_id != thread_id)
                    .map(|watch| {
                        let title = ThreadMetadataStore::try_global(cx)
                            .and_then(|store| store.read(cx).entry(watch.record.thread_id).cloned())
                            .and_then(|metadata| metadata.title)
                            .unwrap_or_else(|| "another Thread".into());
                        (watch.record.thread_id, title)
                    });
                let record = WatchRecord {
                    key: key.clone(),
                    thread_id,
                    started_at: Utc::now(),
                    seen_through: cursor.seen_through,
                    seen_comment_ids: cursor.seen_comment_ids,
                    stop_reason: None,
                    wake_on_failed_checks: false,
                    reported_checks: None,
                };
                this.db_writes
                    .unbounded_send(DatabaseWrite::SaveWatch(record.clone()))
                    .log_err();
                this.watches.insert(key.clone(), Watch::new(record));
                // Turning a Watch on is the developer engaging with the Thread.
                this.set_watch_wakes(thread_id, 0);
                this.start_watch_timer(&key, cx);
                let sent_to_host = this.send_watch_to_host(thread_id, &key, true, None, cx);
                cx.notify();
                (WatchStarted { moved_from }, sent_to_host)
            })?;
            if let Some(sent_to_host) = sent_to_host {
                sent_to_host.await?;
            }
            Ok(started)
        })
    }

    /// Turns the option to also wake the agent on failed checks on or off.
    /// Checks failing when it turns on count as reported.
    pub fn set_wake_on_failed_checks(
        &mut self,
        key: &PullRequestKey,
        wake: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if !self.watches_pull_request(key) {
            return Task::ready(Err(anyhow!(
                "{}/{}#{} isn't watched.",
                key.repository.owner,
                key.repository.name,
                key.number
            )));
        }
        if !wake {
            self.update_failed_checks_option(key, false, None, cx);
            return Task::ready(Ok(()));
        }
        let client = self.client.clone();
        let key = key.clone();
        cx.spawn(async move |this, cx| {
            let host = key.repository.host.clone();
            let token = client
                .token(&host, cx)
                .await
                .with_context(|| format!("Zed has no GitHub token for {host}."))?;
            let checks = client.checks(&key, &token).await.with_context(|| {
                format!(
                    "Couldn't read the checks of {}/{}#{}",
                    key.repository.owner, key.repository.name, key.number
                )
            })?;
            let reported = checks.map(|checks| ReportedChecks {
                failed: checks.failed().map(|check| check.name.clone()).collect(),
                head_sha: checks.head_sha,
            });
            this.update(cx, |this, cx| {
                this.update_failed_checks_option(&key, true, reported, cx)
            })
        })
    }

    fn update_failed_checks_option(
        &mut self,
        key: &PullRequestKey,
        wake: bool,
        reported: Option<ReportedChecks>,
        cx: &mut Context<Self>,
    ) {
        let Some(watch) = self.watches.get_mut(key).filter(|watch| watch.is_active()) else {
            return;
        };
        watch.record.wake_on_failed_checks = wake;
        watch.record.reported_checks = reported;
        self.db_writes
            .unbounded_send(DatabaseWrite::SaveWatch(watch.record.clone()))
            .log_err();
        let thread_id = watch.record.thread_id;
        self.send_wake_on_failed_checks_to_host(thread_id, key, wake, cx);
        cx.notify();
    }

    /// Turns the Watch off, or clears a stopped one.
    pub fn stop_watching(&mut self, key: &PullRequestKey, cx: &mut Context<Self>) {
        if let Some(watch) = self.watches.remove(key) {
            self.db_writes
                .unbounded_send(DatabaseWrite::DeleteWatch(key.clone()))
                .log_err();
            if let Some(sent) =
                self.send_watch_to_host(watch.record.thread_id, key, false, None, cx)
            {
                sent.detach_and_log_err(cx);
            }
            cx.notify();
        }
    }

    pub(super) fn stop_watch(
        &mut self,
        key: &PullRequestKey,
        reason: WatchStopReason,
        cx: &mut Context<Self>,
    ) {
        let Some(thread_id) = self
            .watches
            .get(key)
            .filter(|watch| watch.is_active())
            .map(|watch| watch.record.thread_id)
        else {
            return;
        };
        self.stop_watch_here(key, reason, cx);
        if let Some(sent) = self.send_watch_to_host(thread_id, key, false, Some(reason.name()), cx)
        {
            sent.detach_and_log_err(cx);
        }
    }

    /// Stops the Watch in this app only.
    fn stop_watch_here(
        &mut self,
        key: &PullRequestKey,
        reason: WatchStopReason,
        cx: &mut Context<Self>,
    ) {
        let Some(watch) = self.watches.get_mut(key).filter(|watch| watch.is_active()) else {
            return;
        };
        watch.record.stop_reason = Some(reason);
        watch.poll = None;
        watch.timer = None;
        watch.timer_deadline = None;
        watch.pending = None;
        watch.delivery = None;
        self.db_writes
            .unbounded_send(DatabaseWrite::SaveWatch(watch.record.clone()))
            .log_err();
        cx.notify();
    }

    /// Makes the Watches a Host Thread holds the ones its Host keeps. A
    /// Watch started in another app counts what was published before it
    /// started as seen.
    pub(super) fn apply_host_watches(
        &mut self,
        thread_id: ThreadId,
        host_watches: &[host::Watch],
        cx: &mut Context<Self>,
    ) {
        let mut held = Vec::new();
        for host_watch in host_watches {
            let key = super::host_threads::pull_request_key(&host_watch.pull_request);
            let stop_reason = match &host_watch.stop_reason {
                None => None,
                Some(name) => match WatchStopReason::from_name(name) {
                    Some(reason) => Some(reason),
                    None => {
                        log::warn!(
                            "ignoring a Watch stopped for a reason Zed doesn't know: {name}"
                        );
                        continue;
                    }
                },
            };
            held.push(key.clone());
            let local = self
                .watches
                .get(&key)
                .filter(|watch| watch.record.thread_id == thread_id);
            match local {
                // A Watch stopped here and started again elsewhere starts afresh.
                Some(watch) if watch.is_active() || stop_reason.is_some() => {
                    if let Some(reason) = stop_reason {
                        self.stop_watch_here(&key, reason, cx);
                    }
                    if let Some(watch) = self.watches.get_mut(&key)
                        && watch.record.wake_on_failed_checks != host_watch.wake_on_failed_checks
                    {
                        watch.record.wake_on_failed_checks = host_watch.wake_on_failed_checks;
                        if !host_watch.wake_on_failed_checks {
                            watch.record.reported_checks = None;
                        }
                        self.db_writes
                            .unbounded_send(DatabaseWrite::SaveWatch(watch.record.clone()))
                            .log_err();
                    }
                }
                _ => {
                    // Guessing a start time would wrongly count comments and
                    // checks as seen or not, so a Watch without one isn't taken.
                    let started_at = match DateTime::parse_from_rfc3339(&host_watch.started_at) {
                        Ok(time) => time.with_timezone(&Utc),
                        Err(error) => {
                            log::warn!(
                                "ignoring a Watch with a start time Zed can't read ({:?}): {error}",
                                host_watch.started_at
                            );
                            continue;
                        }
                    };
                    let record = WatchRecord {
                        key: key.clone(),
                        thread_id,
                        started_at,
                        seen_through: Some(started_at),
                        seen_comment_ids: Vec::new(),
                        stop_reason,
                        wake_on_failed_checks: host_watch.wake_on_failed_checks,
                        reported_checks: None,
                    };
                    self.db_writes
                        .unbounded_send(DatabaseWrite::SaveWatch(record.clone()))
                        .log_err();
                    self.watches.insert(key, Watch::new(record));
                }
            }
        }
        let dropped = self
            .watches
            .iter()
            .filter(|(key, watch)| watch.record.thread_id == thread_id && !held.contains(key))
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        for key in dropped {
            self.watches.remove(&key);
            self.db_writes
                .unbounded_send(DatabaseWrite::DeleteWatch(key))
                .log_err();
        }
        self.sync_watches(cx);
    }

    fn set_watch_wakes(&mut self, thread_id: ThreadId, count: u32) {
        let previous = self.watch_wakes.insert(thread_id, count).unwrap_or(0);
        if previous != count {
            self.db_writes
                .unbounded_send(DatabaseWrite::SaveWatchWakes(thread_id, count))
                .log_err();
        }
    }

    /// A message the developer sent resets the wake count.
    pub(super) fn developer_sent_message(&mut self, thread_id: ThreadId) {
        self.set_watch_wakes(thread_id, 0);
    }

    /// Stops the Watches of archived Threads, forgets those of deleted
    /// ones, polls Watches loaded at startup, and sends waiting messages.
    pub(super) fn sync_watches(&mut self, cx: &mut Context<Self>) {
        let Some(thread_metadata) = ThreadMetadataStore::try_global(cx) else {
            return;
        };
        let mut deleted = Vec::new();
        let mut archived = Vec::new();
        let mut to_poll = Vec::new();
        for (key, watch) in &self.watches {
            match thread_metadata.read(cx).entry(watch.record.thread_id) {
                None => deleted.push(key.clone()),
                Some(metadata) if metadata.archived => {
                    if watch.is_active() {
                        archived.push(key.clone());
                    }
                }
                Some(_) => {
                    if watch.is_active() && watch.poll.is_none() && watch.timer.is_none() {
                        to_poll.push(key.clone());
                    }
                }
            }
        }
        for key in deleted {
            self.stop_watching(&key, cx);
        }
        let thread_ids = self
            .watch_wakes
            .keys()
            .filter(|thread_id| thread_metadata.read(cx).entry(**thread_id).is_none())
            .copied()
            .collect::<Vec<_>>();
        for thread_id in thread_ids {
            self.watch_wakes.remove(&thread_id);
        }
        for key in archived {
            self.stop_watch(&key, WatchStopReason::ThreadArchived, cx);
        }
        for key in to_poll {
            self.poll_watch(key, cx);
        }
        // A Thread's session is saved after it loads, so only now can a
        // waiting message find it.
        self.deliver_watch_messages(cx);
    }

    fn start_watch_timer(&mut self, key: &PullRequestKey, cx: &mut Context<Self>) {
        let Some(watch) = self.watches.get_mut(key).filter(|watch| watch.is_active()) else {
            return;
        };
        // Unlike other polls, a Watch keeps polling while Zed isn't focused.
        watch.timer_deadline = Some(cx.background_executor().now() + WATCH_POLL_INTERVAL);
        watch.timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(WATCH_POLL_INTERVAL).await;
            this.update(cx, |this, cx| this.timers_fired(cx)).ok();
        }));
    }

    /// Polls the Watches whose timers are due by `until`.
    pub(super) fn poll_due_watches(&mut self, until: Instant, cx: &mut Context<Self>) {
        let keys = self
            .watches
            .iter()
            .filter(|(_, watch)| {
                watch
                    .timer_deadline
                    .is_some_and(|deadline| deadline <= until)
            })
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        for key in keys {
            if let Some(watch) = self.watches.get_mut(&key) {
                watch.timer = None;
                watch.timer_deadline = None;
            }
            self.poll_watch(key, cx);
        }
    }

    fn poll_watch(&mut self, key: PullRequestKey, cx: &mut Context<Self>) {
        if !self.enabled {
            return;
        }
        let Some(watch) = self.watches.get_mut(&key).filter(|watch| watch.is_active()) else {
            return;
        };
        if watch.poll.is_some() {
            return;
        }
        let client = self.client.clone();
        let read_checks = watch.record.wake_on_failed_checks;
        // Taken now, so Watches due together read their pull requests together.
        let read_ticket = self.client.read_ticket();
        watch.poll = Some(cx.spawn(async move |this, cx| {
            let outcome = async {
                let host = key.repository.host.clone();
                let token = client
                    .token(&host, cx)
                    .await
                    .with_context(|| format!("no GitHub token for {host}"))?;
                let (_, pull_request) = read_ticket
                    .read(vec![(key.clone(), token.clone())])
                    .await
                    .pop()
                    .context("the pull request wasn't read")?;
                let pull_request = pull_request?.context("the pull request isn't visible")?;
                if !pull_request.state.is_open() {
                    return Ok(PollOutcome::Finished(pull_request.state));
                }
                let viewer = client.viewer_login(&host, &token).await?;
                let discussion = client.discussion(&key, &token).await?;
                let checks = if read_checks {
                    client.checks(&key, &token).await?
                } else {
                    None
                };
                anyhow::Ok(PollOutcome::Open {
                    discussion,
                    viewer,
                    checks,
                })
            }
            .await;
            this.update(cx, |this, cx| this.watch_polled(key, outcome, cx))
                .ok();
        }));
    }

    fn watch_polled(
        &mut self,
        key: PullRequestKey,
        outcome: Result<PollOutcome>,
        cx: &mut Context<Self>,
    ) {
        let Some(watch) = self.watches.get_mut(&key).filter(|watch| watch.is_active()) else {
            return;
        };
        watch.poll = None;
        match outcome {
            Err(error) => {
                watch.failed_polls += 1;
                log::error!(
                    "Watch failed to read {}/{}#{} ({} in a row): {error:#}",
                    key.repository.owner,
                    key.repository.name,
                    key.number,
                    watch.failed_polls
                );
                if watch.failed_polls >= MAX_FAILED_POLLS {
                    self.stop_watch(&key, WatchStopReason::PollsFailed, cx);
                    return;
                }
            }
            Ok(PollOutcome::Finished(state)) => {
                let reason = if state == PullRequestState::Merged {
                    WatchStopReason::Merged
                } else {
                    WatchStopReason::Closed
                };
                self.stop_watch(&key, reason, cx);
                return;
            }
            Ok(PollOutcome::Open {
                discussion,
                viewer,
                checks,
            }) => {
                watch.failed_polls = 0;
                // What is found while a message is on its way is read again
                // once the record moved past what it carries.
                if watch.delivery.is_none() {
                    self.process_poll(&key, &discussion, &viewer, checks.as_ref(), cx);
                }
            }
        }
        self.start_watch_timer(&key, cx);
    }

    fn process_poll(
        &mut self,
        key: &PullRequestKey,
        discussion: &PullRequestDiscussion,
        viewer: &SharedString,
        checks: Option<&PullRequestChecks>,
        cx: &mut Context<Self>,
    ) {
        let Some(watch) = self.watches.get_mut(key) else {
            return;
        };
        let cursor = Cursor::of(&watch.record);
        let new_comments = published_comments(discussion)
            .filter(|(published_at, id)| cursor.is_new(*published_at, id))
            .collect::<Vec<_>>();
        if watch.restored {
            watch.restored = false;
            watch.arrived_while_closed = new_comments.iter().map(|(_, id)| (*id).clone()).collect();
        }
        let next_cursor = cursor.advanced(new_comments);
        let handled_elsewhere = &watch.handled_elsewhere;
        let failures = checks
            .filter(|_| watch.record.wake_on_failed_checks)
            .and_then(|checks| {
                let (reported, failed) = new_failures(&watch.record, checks)?;
                let failed = failed
                    .into_iter()
                    .filter(|check| !handled_elsewhere.contains(&failed_check_event(checks, check)))
                    .collect::<Vec<_>>();
                Some((checks, reported, failed))
            });

        let conversations = discussion
            .review_conversations
            .iter()
            .filter_map(|conversation| {
                let new_comments = conversation
                    .comments
                    .iter()
                    .filter(|comment| {
                        comment
                            .published_at
                            .is_some_and(|published_at| cursor.is_new(published_at, &comment.id))
                            && !comment.author.eq_ignore_ascii_case(viewer)
                            && !handled_elsewhere.contains(&review_comment_event(&comment.id))
                    })
                    .map(|comment| NewComment {
                        id: comment.id.clone(),
                        arrived_while_closed: watch.arrived_while_closed.contains(&comment.id),
                    })
                    .collect::<Vec<_>>();
                (!new_comments.is_empty()).then(|| WatchedConversation {
                    review_conversation: conversation.clone(),
                    new_comments,
                })
            })
            .collect::<Vec<_>>();

        let failures_to_report = failures
            .as_ref()
            .is_some_and(|(_, _, failed)| !failed.is_empty());
        if conversations.is_empty() && !failures_to_report {
            // Only the developer's own comments are new, or what's new
            // another app already woke the Thread about.
            let reported = failures.map(|(_, reported, _)| reported);
            if next_cursor != cursor || reported.is_some() {
                watch.record.seen_through = next_cursor.seen_through;
                watch.record.seen_comment_ids = next_cursor.seen_comment_ids;
                if reported.is_some() {
                    watch.record.reported_checks = reported;
                }
                self.db_writes
                    .unbounded_send(DatabaseWrite::SaveWatch(watch.record.clone()))
                    .log_err();
            }
            watch.handled_elsewhere.clear();
            return;
        }
        let mut events = conversations
            .iter()
            .flat_map(|conversation| &conversation.new_comments)
            .map(|comment| review_comment_event(&comment.id))
            .collect::<Vec<_>>();

        let thread_id = watch.record.thread_id;
        let folder = self.threads.get(&thread_id).and_then(|thread| {
            thread
                .folders
                .iter()
                .find(|folder| folder.link.as_ref().is_some_and(|link| link.key == *key))
                .or(thread.folders.first())
                .map(|folder| folder.path.clone())
        });
        let Some(folder) = folder else {
            return;
        };
        let repository_name = self
            .repository_for_path(&folder)
            .map(|repository| repository.read(cx).display_name())
            .unwrap_or_else(|| key.repository.name.clone());
        let mut parts = Vec::new();
        if !conversations.is_empty() {
            parts.push(watch_message(
                &repository_name,
                &folder,
                key,
                &conversations,
            ));
        }
        let mut reported_checks = None;
        if let Some((checks, reported, failed)) = failures {
            reported_checks = Some(reported);
            if !failed.is_empty() {
                events.extend(failed.iter().map(|check| failed_check_event(checks, check)));
                parts.push(watch_checks_message(
                    &FixChecks {
                        repository_name,
                        folder,
                        key: key.clone(),
                        branch: checks.head_ref_name.clone(),
                        failed,
                    },
                    &checks.head_sha,
                ));
            }
        }
        let Some(watch) = self.watches.get_mut(key) else {
            return;
        };
        watch.pending = Some(PendingWake {
            message: parts.join("\n\n"),
            events,
            cursor: next_cursor,
            checks: reported_checks,
            load_requested: false,
        });
        cx.notify();
        self.deliver_watch_message(key, cx);
    }

    /// A Thread changed state, or was loaded: sends the messages waiting for it.
    pub(super) fn deliver_watch_messages(&mut self, cx: &mut Context<Self>) {
        let keys = self
            .watches
            .iter()
            .filter(|(_, watch)| watch.pending.is_some() && watch.delivery.is_none())
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        for key in keys {
            self.deliver_watch_message(&key, cx);
        }
    }

    /// Sends the waiting message once the Thread is loaded and idle: not
    /// generating and not waiting for permission. A Thread that runs in a
    /// Host needn't be loaded or idle: its Host wakes it, or queues the
    /// message while it's busy.
    fn deliver_watch_message(&mut self, key: &PullRequestKey, cx: &mut Context<Self>) {
        let Some(watch) = self.watches.get(key) else {
            return;
        };
        if !watch.is_active() || watch.delivery.is_some() || watch.pending.is_none() {
            return;
        }
        let thread_id = watch.record.thread_id;
        match self.host_for_wake_up(thread_id, cx) {
            Some(Ok((state, session_id))) => {
                self.wake_up_through_host(key, state, session_id, cx);
                return;
            }
            // Loading the Thread Attaches to its Host again.
            Some(Err(_)) => {
                self.load_thread_for_watch(key, thread_id, cx);
                return;
            }
            None => {}
        }
        let Some(thread) = self.live_thread(thread_id, cx) else {
            self.load_thread_for_watch(key, thread_id, cx);
            return;
        };
        let is_busy = {
            let thread = thread.read(cx);
            thread.status() != ThreadStatus::Idle || thread.is_waiting_for_confirmation()
        };
        if is_busy {
            return;
        }
        let Some(watch) = self.watches.get_mut(key) else {
            return;
        };
        let Some(pending) = watch.pending.as_ref() else {
            return;
        };
        let cursor = pending.cursor.clone();
        let reported_checks = pending.checks.clone();
        let content = vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
            pending.message.clone(),
        ))];
        let submission = thread.update(cx, |thread, cx| thread.send_message(content, cx));
        let key = key.clone();
        watch.delivery = Some(cx.spawn(async move |this, cx| {
            let result = submission.await;
            this.update(cx, |this, cx| {
                this.watch_message_sent(key, cursor, reported_checks, result, cx)
            })
            .ok();
        }));
    }

    /// Asks the loader, once per waiting message, to load the Thread, so
    /// that the message can reach it.
    fn load_thread_for_watch(
        &mut self,
        key: &PullRequestKey,
        thread_id: ThreadId,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self
            .watches
            .get_mut(key)
            .and_then(|watch| watch.pending.as_mut())
        else {
            return;
        };
        if !pending.load_requested {
            pending.load_requested = true;
            if let Some(loader) = cx.try_global::<WatchThreadLoader>() {
                let loader = loader.0.clone();
                cx.defer(move |cx| loader(thread_id, cx));
            }
        }
    }

    fn wake_up_through_host(
        &mut self,
        key: &PullRequestKey,
        state: Entity<HostConnectionState>,
        session_id: acp_v2::SessionId,
        cx: &mut Context<Self>,
    ) {
        let Some(watch) = self.watches.get_mut(key) else {
            return;
        };
        let Some(pending) = watch.pending.as_ref() else {
            return;
        };
        let cursor = pending.cursor.clone();
        let reported_checks = pending.checks.clone();
        let request = host::WatchWakeUpRequest {
            session_id,
            pull_request: super::host_threads::pull_request_ref(key),
            events: pending.events.clone(),
            prompt: vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                pending.message.clone(),
            ))],
        };
        let response = state.update(cx, |state, cx| state.wake_up(request, cx));
        let key = key.clone();
        watch.delivery = Some(cx.spawn(async move |this, cx| {
            let result = response.await;
            this.update(cx, |this, cx| {
                this.host_woke_thread(key, cursor, reported_checks, result, cx)
            })
            .log_err();
        }));
    }

    fn host_woke_thread(
        &mut self,
        key: PullRequestKey,
        cursor: Cursor,
        reported_checks: Option<ReportedChecks>,
        result: Result<WatchWakeUpResponse>,
        cx: &mut Context<Self>,
    ) {
        let Some(watch) = self.watches.get_mut(&key).filter(|watch| watch.is_active()) else {
            return;
        };
        watch.delivery = None;
        watch.pending = None;
        match result {
            Ok(WatchWakeUpResponse {
                outcome: WatchWakeUpOutcome::Sent | WatchWakeUpOutcome::Queued,
                ..
            }) => self.watch_message_delivered(key, cursor, reported_checks, cx),
            Ok(WatchWakeUpResponse {
                outcome: WatchWakeUpOutcome::AlreadyHandled,
                handled,
            }) if !handled.is_empty() => {
                // Another app woke the Thread about some of the events: read
                // the pull request again and send a message about the rest.
                watch.handled_elsewhere.extend(handled);
                self.poll_watch(key, cx);
            }
            Ok(response) => {
                log::error!(
                    "the Host gave a Watch wake-up for {}/{}#{} an answer Zed can't use: {response:?}",
                    key.repository.owner,
                    key.repository.name,
                    key.number
                );
                cx.notify();
            }
            Err(error) => {
                log::error!(
                    "the Host didn't wake the Thread for {}/{}#{}: {error:#}",
                    key.repository.owner,
                    key.repository.name,
                    key.number
                );
                cx.notify();
            }
        }
    }

    fn watch_message_sent(
        &mut self,
        key: PullRequestKey,
        cursor: Cursor,
        reported_checks: Option<ReportedChecks>,
        result: Result<Option<acp_thread::SubmissionResponse>>,
        cx: &mut Context<Self>,
    ) {
        let Some(watch) = self.watches.get_mut(&key).filter(|watch| watch.is_active()) else {
            return;
        };
        watch.delivery = None;
        // The next poll builds the message again from the cursor.
        watch.pending = None;
        match result {
            Ok(Some(_)) => {}
            Ok(None) => {
                log::info!(
                    "the Watch message for {}/{}#{} was cancelled; the next poll sends it again",
                    key.repository.owner,
                    key.repository.name,
                    key.number
                );
                cx.notify();
                return;
            }
            Err(error) => {
                log::error!(
                    "the Thread didn't accept the Watch message for {}/{}#{}: {error:#}",
                    key.repository.owner,
                    key.repository.name,
                    key.number
                );
                cx.notify();
                return;
            }
        }
        self.watch_message_delivered(key, cursor, reported_checks, cx);
    }

    /// Moves the Watch past what the message carried, and counts the wake.
    fn watch_message_delivered(
        &mut self,
        key: PullRequestKey,
        cursor: Cursor,
        reported_checks: Option<ReportedChecks>,
        cx: &mut Context<Self>,
    ) {
        let Some(watch) = self.watches.get_mut(&key).filter(|watch| watch.is_active()) else {
            return;
        };
        watch.handled_elsewhere.clear();
        watch.record.seen_through = cursor.seen_through;
        watch.record.seen_comment_ids = cursor.seen_comment_ids;
        if reported_checks.is_some() {
            watch.record.reported_checks = reported_checks;
        }
        self.db_writes
            .unbounded_send(DatabaseWrite::SaveWatch(watch.record.clone()))
            .log_err();
        let thread_id = watch.record.thread_id;
        let wakes = self.watch_wakes(thread_id) + 1;
        self.set_watch_wakes(thread_id, wakes);
        if wakes >= WAKE_LIMIT {
            let keys = self
                .watches
                .iter()
                .filter(|(_, watch)| watch.record.thread_id == thread_id)
                .map(|(key, _)| key.clone())
                .collect::<Vec<_>>();
            for key in keys {
                self.stop_watch(&key, WatchStopReason::WakeLimit, cx);
            }
        }
        cx.notify();
    }

    /// The Thread's live entity, in an agent panel or held by the Host.
    fn live_thread(&mut self, thread_id: ThreadId, cx: &App) -> Option<Entity<AcpThread>> {
        let metadata = ThreadMetadataStore::try_global(cx)?
            .read(cx)
            .entry(thread_id)
            .cloned()?;
        if let Some(thread) = HostThreads::try_global(cx)
            .and_then(|host_threads| host_threads.read(cx).held_thread(thread_id).cloned())
        {
            return Some(thread);
        }
        let session_id = metadata.session_id.as_ref()?;
        self.acp_threads.retain(|thread| thread.upgrade().is_some());
        self.acp_threads
            .iter()
            .filter_map(|thread| thread.upgrade())
            .find(|thread| {
                let thread = thread.read(cx);
                thread.session_id() == session_id
                    && thread.connection().agent_id() == metadata.agent_id
            })
    }
}

fn review_comment_event(id: &SharedString) -> WatchEvent {
    WatchEvent::ReviewComment { id: id.to_string() }
}

fn failed_check_event(checks: &PullRequestChecks, check: &Check) -> WatchEvent {
    WatchEvent::FailedCheck {
        head_sha: checks.head_sha.to_string(),
        name: check.name.to_string(),
    }
}

fn status(key: &PullRequestKey, watch: &Watch) -> WatchStatus {
    WatchStatus {
        key: key.clone(),
        thread_id: watch.record.thread_id,
        stop_reason: watch.record.stop_reason,
        queued: watch.pending.is_some(),
        wakes_on_failed_checks: watch.record.wake_on_failed_checks,
    }
}
