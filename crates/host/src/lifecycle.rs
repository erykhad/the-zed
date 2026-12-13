use crate::{Host, HostThreadStatus};
use futures::{FutureExt as _, StreamExt as _, channel::mpsc};
use scheduler::{Instant, Task};
use std::time::Duration;

/// How long a Host stays up once nothing is running, waiting or Attached.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// How long a Host stays up with nothing Attached, whatever its Threads are
/// doing, so that an abandoned machine doesn't run an agent forever.
pub const UNATTENDED_TIMEOUT: Duration = Duration::from_secs(30 * 24 * 60 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExitRules {
    pub idle_timeout: Duration,
    pub unattended_timeout: Duration,
}

impl Default for ExitRules {
    fn default() -> Self {
        Self {
            idle_timeout: IDLE_TIMEOUT,
            unattended_timeout: UNATTENDED_TIMEOUT,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitReason {
    /// Nothing was running, waiting or Attached for the idle timeout.
    Idle,
    /// Nothing was Attached for the unattended timeout. The Host stopped its
    /// Threads.
    Unattended,
    /// A client asked the Host to restart when idle, and then nothing was
    /// running or waiting. Clients may still be Attached.
    Restart,
}

/// Whether a Thread in `status` keeps the Host up. A usage-reset wait counts
/// through `Host::is_waiting_for_usage_reset` instead, which leaves out a
/// wait with no known reset time.
pub(crate) fn keeps_host_up(status: HostThreadStatus) -> bool {
    match status {
        HostThreadStatus::Running | HostThreadStatus::WaitingForYou => true,
        HostThreadStatus::NeedsSignIn
        | HostThreadStatus::Stopped
        | HostThreadStatus::WaitingForUsageReset
        | HostThreadStatus::Unknown => false,
    }
}

pub(crate) struct Activity {
    pub(crate) attached: bool,
    pub(crate) working: bool,
    pub(crate) restart_requested: bool,
    pub(crate) live_agents: usize,
}

/// Since when the Host has been idle and unattended.
struct ExitClock {
    idle_since: Option<Instant>,
    unattended_since: Option<Instant>,
}

impl ExitClock {
    fn observe(&mut self, activity: &Activity, now: Instant) {
        if activity.attached {
            self.unattended_since = None;
        } else {
            self.unattended_since.get_or_insert(now);
        }
        if activity.attached || activity.working {
            self.idle_since = None;
        } else {
            self.idle_since.get_or_insert(now);
        }
    }

    fn idle_deadline(&self, rules: &ExitRules) -> Option<Instant> {
        Some(self.idle_since? + rules.idle_timeout)
    }

    fn unattended_deadline(&self, rules: &ExitRules) -> Option<Instant> {
        Some(self.unattended_since? + rules.unattended_timeout)
    }

    fn exit_reason(&self, rules: &ExitRules, now: Instant) -> Option<ExitReason> {
        if self
            .idle_deadline(rules)
            .is_some_and(|deadline| now >= deadline)
        {
            Some(ExitReason::Idle)
        } else if self
            .unattended_deadline(rules)
            .is_some_and(|deadline| now >= deadline)
        {
            Some(ExitReason::Unattended)
        } else {
            None
        }
    }

    fn next_deadline(&self, rules: &ExitRules) -> Option<Instant> {
        match (self.idle_deadline(rules), self.unattended_deadline(rules)) {
            (Some(idle), Some(unattended)) => Some(idle.min(unattended)),
            (idle, unattended) => idle.or(unattended),
        }
    }
}

impl Host {
    /// Resolves once the Host should exit under `rules`, after it has stopped
    /// its agents. The Host stays up while anything is Attached or any Thread
    /// is running or waiting, and exits the idle timeout after that ends.
    /// With nothing Attached for the unattended timeout, it exits whatever
    /// its Threads are doing, and they stop. After [`Host::restart_when_idle`]
    /// it exits as soon as nothing is running or waiting, even with clients
    /// Attached.
    pub fn wait_for_exit(&self, rules: ExitRules) -> Task<ExitReason> {
        let (watcher, mut changes) = mpsc::unbounded();
        self.state().lifecycle_watchers.push(watcher);
        let host = self.clone();
        self.0.executor.spawn(async move {
            let executor = host.0.executor.clone();
            let mut clock = ExitClock {
                idle_since: Some(host.0.created_at),
                unattended_since: Some(host.0.created_at),
            };
            let reason = loop {
                let now = executor.now();
                let activity = host.activity();
                if activity.restart_requested && !activity.working {
                    break ExitReason::Restart;
                }
                clock.observe(&activity, now);
                if let Some(reason) = clock.exit_reason(&rules, now) {
                    break reason;
                }
                let timer = clock
                    .next_deadline(&rules)
                    .map(|deadline| executor.timer(deadline.saturating_duration_since(now)));
                let timer = async move {
                    match timer {
                        Some(timer) => timer.await,
                        None => futures::future::pending().await,
                    }
                };
                futures::select_biased! {
                    _ = changes.next() => {}
                    _ = timer.fuse() => {}
                }
            };
            log::info!("the Host exits: {reason:?}");
            host.stop_agents();
            while host.activity().live_agents > 0 {
                if changes.next().await.is_none() {
                    break;
                }
            }
            reason
        })
    }
}
