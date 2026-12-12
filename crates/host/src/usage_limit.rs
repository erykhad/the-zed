//! Usage-limit auto-continue: a Thread that a Claude usage limit stops
//! continues by itself once the limit resets, whether or not anything is
//! Attached. Zed does the same for Threads that aren't on a Host, from the
//! same `claude_limits` crate, so both send the same message at the same
//! time.

use crate::{
    Host, HostInner, HostState, LaunchDescription, RunningAgent, ThreadKey, ThreadStatus,
    ThreadStatusNotification,
};
use agent_client_protocol::{Error, UntypedMessage, v2::schema as acp};
use chrono::{DateTime, TimeDelta, Utc};
use claude_limits::{
    CONTINUE_AFTER_USAGE_LIMIT_PROMPT, CONTINUE_DELAY_AFTER_RESET, CredentialStore,
    MAX_AUTOMATIC_CONTINUES, RATE_LIMIT_META_KEY, RESET_TIME_LOOKUP_TIMEOUT, SystemCredentialStore,
    USAGE_LIMIT_CHECK_INTERVAL,
};
use futures::{FutureExt as _, future::BoxFuture};
use http_client::HttpClient;
use scheduler::{BackgroundExecutor, Task};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{Arc, Weak, atomic::Ordering},
};

/// Zed's `agent_servers::CLAUDE_AGENT_ID`. Only Claude Agent reports
/// Claude's usage limits.
const CLAUDE_AGENT_ID: &str = "claude-acp";

/// Claude's OAuth usage endpoint, asked with the credentials an agent uses
/// on the Host's machine. The Host asks it when a usage limit stops a Thread
/// and Claude Agent didn't say when the limit resets.
pub struct ClaudeUsageEndpoint {
    http_client: Arc<dyn HttpClient>,
    credential_store: Option<Arc<dyn CredentialStore>>,
}

impl ClaudeUsageEndpoint {
    pub fn new(http_client: Arc<dyn HttpClient>) -> Self {
        Self {
            http_client,
            credential_store: None,
        }
    }

    /// Reads the credentials from `credential_store` instead of the ones
    /// each agent uses.
    pub fn with_credential_store(
        credential_store: Arc<dyn CredentialStore>,
        http_client: Arc<dyn HttpClient>,
    ) -> Self {
        Self {
            http_client,
            credential_store: Some(credential_store),
        }
    }

    /// When the latest of the used-up limits of the account that `launch`
    /// runs as resets.
    fn exhausted_until(
        &self,
        launch: &LaunchDescription,
        now: DateTime<Utc>,
    ) -> BoxFuture<'static, anyhow::Result<Option<DateTime<Utc>>>> {
        let credential_store = self.credential_store.clone().unwrap_or_else(|| {
            Arc::new(SystemCredentialStore::new(
                launch.env.get("CLAUDE_CONFIG_DIR").map(PathBuf::from),
            ))
        });
        let http_client = self.http_client.clone();
        async move {
            let usage =
                claude_limits::fetch_usage(credential_store.as_ref(), http_client.as_ref(), now)
                    .await?;
            Ok(usage.and_then(|usage| usage.exhausted_until(now)))
        }
        .boxed()
    }
}

/// A Thread's usage-limit auto-continue.
#[derive(Default)]
pub(crate) struct UsageLimit {
    /// Like Zed, the Host gives up on a Thread that a limit keeps stopping.
    /// A client's prompt starts the count again.
    automatic_continues: usize,
    wait: Option<Wait>,
}

struct Wait {
    resets_at: Option<DateTime<Utc>>,
    reset_time_unknown: bool,
    /// Finds the reset time if needed, then continues the Thread. Dropping
    /// it cancels the auto-continue.
    task: Task<()>,
}

impl UsageLimit {
    /// Reports a Thread that stopped and waits for the usage reset as
    /// waiting, with the reset time.
    pub(crate) fn apply_to(&self, notification: &mut ThreadStatusNotification) {
        if let Some(wait) = &self.wait
            && notification.status == ThreadStatus::Stopped
        {
            notification.status = ThreadStatus::WaitingForUsageReset;
            notification.resets_at = wait.resets_at;
            notification.reset_time_unknown = wait.reset_time_unknown;
        }
    }

    /// Whether the Host is going to continue the Thread.
    pub(crate) fn will_continue(&self) -> bool {
        self.wait
            .as_ref()
            .is_some_and(|wait| !wait.reset_time_unknown)
    }
}

impl Host {
    /// Whether any Thread waits for a usage reset that the Host is going to
    /// continue it after. Its timer lives only in the Host, so the Host must
    /// stay up for it.
    pub fn is_waiting_for_usage_reset(&self) -> bool {
        self.state()
            .threads
            .values()
            .any(|thread| thread.usage_limit.will_continue())
    }

    /// Sets the Host up to ask Claude's usage endpoint when a usage limit
    /// came without a reset time.
    pub fn set_usage_endpoint(&self, endpoint: ClaudeUsageEndpoint) {
        self.state().usage_endpoint = Some(Arc::new(endpoint));
    }

    /// Whether a Thread that a usage limit stopped continues by itself once
    /// the limit resets. On by default. Turning it off ends the waits.
    pub fn set_continue_after_usage_limit(&self, enabled: bool) {
        let was_enabled = self
            .0
            .continue_after_usage_limit
            .swap(enabled, Ordering::SeqCst);
        if enabled || !was_enabled {
            return;
        }
        let waiting = self
            .state()
            .threads
            .iter()
            .filter(|(_, thread)| thread.usage_limit.wait.is_some())
            .map(|(thread_key, _)| thread_key.clone())
            .collect::<Vec<_>>();
        for thread_key in waiting {
            self.cancel_usage_limit_wait(&thread_key);
        }
    }

    /// Starts or ends the wait for a usage reset after the Thread recorded
    /// the session update `params`. Runs under the state lock, so that the
    /// status that the update changes already includes the wait.
    pub(crate) fn track_usage_limit(
        &self,
        state: &mut HostState,
        thread_key: &ThreadKey,
        params: &Value,
    ) {
        let Some(update) = params
            .get("update")
            .filter(|update| update["sessionUpdate"] == "state_update")
        else {
            return;
        };
        let state_update = match serde_json::from_value::<acp::SessionUpdate>(update.clone()) {
            Ok(acp::SessionUpdate::StateUpdate(state_update)) => state_update,
            Ok(_) => return,
            Err(error) => {
                log::debug!("couldn't read a state update: {error}");
                return;
            }
        };
        let error = match state_update {
            acp::StateUpdate::Idle(idle) => match idle.stop_reason {
                Some(acp::StopReason::Error(stop_reason)) => stop_reason.error,
                _ => None,
            },
            // The Thread works again, after the Host's continue message or
            // a client's prompt.
            _ => {
                if let Some(thread) = state.threads.get_mut(thread_key) {
                    thread.usage_limit.wait = None;
                }
                return;
            }
        };
        let Some(error) = error else {
            return;
        };
        if thread_key.agent_id.as_str() != CLAUDE_AGENT_ID
            || !self.0.continue_after_usage_limit.load(Ordering::SeqCst)
            || claude_limits::usage_limit_message(&error.message).is_none()
        {
            return;
        }

        let usage_endpoint = state.usage_endpoint.clone();
        let Some(thread) = state.threads.get_mut(thread_key) else {
            return;
        };
        let lookup = usage_endpoint.zip(thread.record.as_ref().map(|record| record.launch.clone()));
        if thread.usage_limit.automatic_continues >= MAX_AUTOMATIC_CONTINUES {
            return;
        }
        let now = utc_now(&self.0.executor);
        let reported = |rate_limit_info: Option<&Value>| {
            claude_limits::usage_limit_resets_at(rate_limit_info, None, now)
        };
        let resets_at = reported(error.data.as_ref().and_then(|data| data.get("rateLimit")))
            .or_else(|| reported(thread.log.usage_meta(RATE_LIMIT_META_KEY)));
        let task = self.0.executor.spawn(continue_after_reset(
            Arc::downgrade(&self.0),
            self.0.executor.clone(),
            thread_key.clone(),
            resets_at,
            lookup,
        ));
        thread.usage_limit.wait = Some(Wait {
            resets_at,
            reset_time_unknown: false,
            task,
        });
    }

    /// A client's prompt starts the count of automatic continues again.
    pub(crate) fn reset_automatic_continues(&self, thread_key: &ThreadKey) {
        if let Some(thread) = self.state().threads.get_mut(thread_key) {
            thread.usage_limit.automatic_continues = 0;
        }
    }

    /// Stop cancels a pending auto-continue.
    pub(crate) fn cancel_usage_limit_wait(&self, thread_key: &ThreadKey) {
        let wait = self
            .state()
            .threads
            .get_mut(thread_key)
            .and_then(|thread| thread.usage_limit.wait.take());
        if wait.is_some() {
            self.send_status(thread_key);
        }
    }

    fn set_reset_time(&self, thread_key: &ThreadKey, resets_at: Option<DateTime<Utc>>) {
        if let Some(wait) = self
            .state()
            .threads
            .get_mut(thread_key)
            .and_then(|thread| thread.usage_limit.wait.as_mut())
        {
            wait.resets_at = resets_at;
            wait.reset_time_unknown = resets_at.is_none();
        }
        self.send_status(thread_key);
    }

    fn send_usage_limit_continue(&self, thread_key: &ThreadKey) {
        {
            let mut state = self.state();
            let Some(thread) = state.threads.get_mut(thread_key) else {
                return;
            };
            let Some(wait) = thread.usage_limit.wait.take() else {
                return;
            };
            // This runs in that task, which must not cancel itself.
            wait.task.detach();
            thread.usage_limit.automatic_continues += 1;
            state.lifecycle_changed();
        }
        // Messages queued before the limit still go after the continued task.
        self.send_ahead_of_message_queue(thread_key);
        // The agent may have stopped during the wait. This relaunches it and
        // resumes the session.
        let startup = match self.thread_session(thread_key) {
            Some(Ok(startup)) => startup,
            Some(Err(error)) => {
                self.continue_failed(thread_key, &error);
                return;
            }
            None => {
                self.continue_failed(thread_key, &Error::internal_error().data("no record"));
                return;
            }
        };
        let thread_key = thread_key.clone();
        self.when_started(startup, move |host, agent| match agent {
            Ok(agent) => host.send_continue_message(&thread_key, &agent),
            Err(error) => host.continue_failed(&thread_key, &error),
        });
    }

    fn send_continue_message(&self, thread_key: &ThreadKey, agent: &RunningAgent) {
        self.thread_sent_message(thread_key);
        let prompt = UntypedMessage::new(
            "session/prompt",
            json!({
                "sessionId": thread_key.session_id,
                "prompt": [{"type": "text", "text": CONTINUE_AFTER_USAGE_LIMIT_PROMPT}],
            }),
        );
        let weak_host = Arc::downgrade(&self.0);
        let sent = prompt.and_then(|prompt| {
            let thread_key = thread_key.clone();
            agent
                .connection
                .prepare_request(prompt)
                .on_receiving_result(async move |result| {
                    if let Some(host) = Host::upgrade(&weak_host) {
                        match result {
                            Ok(_) => host.prompt_answered(&thread_key, true),
                            Err(error) => host.continue_failed(&thread_key, &error),
                        }
                    }
                    Ok(())
                })
        });
        if let Err(error) = sent {
            self.continue_failed(thread_key, &error);
        }
    }

    fn continue_failed(&self, thread_key: &ThreadKey, error: &Error) {
        log::warn!(
            "couldn't continue {} on {} after the usage limit: {error}",
            thread_key.session_id,
            thread_key.agent_id
        );
        self.prompt_answered(thread_key, false);
        self.send_status(thread_key);
    }

    /// Tells the Thread's Attached clients its status.
    fn send_status(&self, thread_key: &ThreadKey) {
        let mut state = self.state();
        state.lifecycle_changed();
        let Some(thread) = state.threads.get(thread_key) else {
            return;
        };
        let status = thread.status_notification(&thread_key.session_id);
        for connection in state.attached_clients(thread_key) {
            if let Err(error) = connection.send_notification(status.clone()) {
                log::debug!("couldn't send a Thread's status: {error}");
            }
        }
    }
}

async fn continue_after_reset(
    weak_host: Weak<HostInner>,
    executor: BackgroundExecutor,
    thread_key: ThreadKey,
    reported_resets_at: Option<DateTime<Utc>>,
    lookup: Option<(Arc<ClaudeUsageEndpoint>, LaunchDescription)>,
) {
    let resets_at = match reported_resets_at {
        Some(resets_at) => resets_at,
        None => {
            let resets_at = match lookup {
                Some((endpoint, launch)) => look_up_reset_time(&executor, &endpoint, &launch).await,
                None => None,
            };
            let Some(host) = Host::upgrade(&weak_host) else {
                return;
            };
            host.set_reset_time(&thread_key, resets_at);
            match resets_at {
                Some(resets_at) => resets_at,
                None => return,
            }
        }
    };

    // Like Claude Code, wait a little past the reset. The executor's clock
    // can stand still while the computer sleeps, so the wall clock is
    // checked often too.
    let continue_at = resets_at + CONTINUE_DELAY_AFTER_RESET;
    loop {
        let now = utc_now(&executor);
        if now >= continue_at {
            break;
        }
        let remaining = (continue_at - now).to_std().unwrap_or_default();
        executor
            .timer(remaining.min(USAGE_LIMIT_CHECK_INTERVAL))
            .await;
    }
    if let Some(host) = Host::upgrade(&weak_host) {
        host.send_usage_limit_continue(&thread_key);
    }
}

/// Asks the usage endpoint until it reports a used-up limit, which can take
/// a while after Claude Agent hit it.
async fn look_up_reset_time(
    executor: &BackgroundExecutor,
    endpoint: &ClaudeUsageEndpoint,
    launch: &LaunchDescription,
) -> Option<DateTime<Utc>> {
    let deadline =
        utc_now(executor) + TimeDelta::from_std(RESET_TIME_LOOKUP_TIMEOUT).unwrap_or_default();
    loop {
        let now = utc_now(executor);
        match endpoint.exhausted_until(launch, now).await {
            Ok(Some(resets_at)) if resets_at > now => return Some(resets_at),
            Ok(_) => {}
            Err(error) => log::warn!("couldn't check Claude usage: {error:#}"),
        }
        if utc_now(executor) >= deadline {
            return None;
        }
        executor.timer(USAGE_LIMIT_CHECK_INTERVAL).await;
    }
}

fn utc_now(executor: &BackgroundExecutor) -> DateTime<Utc> {
    executor.scheduler().clock().utc_now()
}
