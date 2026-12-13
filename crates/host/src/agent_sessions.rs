//! Which agent process runs each Thread's session: relaunching a stopped
//! agent with the launch the Thread was created with, building the record of
//! a session from before the Host, and stopping agent processes nobody uses.

use crate::{
    AgentGeneration, AgentStartup, ClientId, Host, HostState, HostThreadStatus, RunningAgent,
    ThreadKey,
    records::{self, LogEntry},
    respond, session_location,
    thread_log::ThreadLog,
};
use agent_client_protocol::{Error, UntypedMessage, v2::Responder};
use collections::HashSet;
use futures::FutureExt as _;
use scheduler::{Instant, Task};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

/// How long an agent process runs with none of its Threads running, waiting
/// for an answer or Attached, before the Host stops it.
pub const AGENT_IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// A client's resume of a session whose record is still being built.
pub(crate) struct WaitingResume {
    client_id: ClientId,
    request: UntypedMessage,
    responder: Responder,
}

/// The agent process a Thread's session is live in, or is being resumed in.
pub(crate) struct LiveSession {
    pub(crate) generation: AgentGeneration,
    /// Resolves once the session is live, to the agent running it.
    pub(crate) ready: AgentStartup,
}

impl LiveSession {
    pub(crate) fn running(agent: Arc<RunningAgent>) -> Self {
        let generation = agent.generation;
        let ready = Task::ready(Ok(agent)).shared();
        // A shared future reports its output only once it has been polled.
        ready.clone().now_or_never();
        Self { generation, ready }
    }

    fn failed(&self) -> bool {
        matches!(self.ready.peek(), Some(Err(_)))
    }
}

/// When an agent process last became idle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct IdleSince(Instant);

/// Whether a Thread with this status needs its agent process. A Thread
/// waiting for a usage reset doesn't: the continue message relaunches it.
fn keeps_agent_running(status: HostThreadStatus) -> bool {
    match status {
        HostThreadStatus::Running | HostThreadStatus::WaitingForYou => true,
        // The Host continues the Thread after the reset, which relaunches the
        // agent, so the agent can stop meanwhile.
        HostThreadStatus::NeedsSignIn
        | HostThreadStatus::Stopped
        | HostThreadStatus::WaitingForUsageReset
        | HostThreadStatus::Unknown => false,
    }
}

impl Host {
    /// The agent process that runs a Thread the Host has a record of, or
    /// `None` for one it doesn't know. A session that no process runs is
    /// resumed first, without replay, since the Host already recorded its
    /// history, in a process started with the launch the Thread was created
    /// with.
    pub(crate) fn thread_session(
        &self,
        thread_key: &ThreadKey,
    ) -> Option<Result<AgentStartup, Error>> {
        let mut state = self.state();
        let thread = state.threads.get(thread_key)?;
        let record = thread.record.as_ref()?;
        if let Some(session) = &thread.session
            && !session.failed()
        {
            return Some(Ok(session.ready.clone()));
        }
        let launch = record.launch.clone();
        let mut params = record.location.clone();
        let startup =
            match self.agent_process(&mut state, &thread_key.agent_id, Some(&launch), None) {
                Ok(startup) => startup,
                Err(error) => return Some(Err(error)),
            };
        let generation = state
            .agents
            .iter()
            .find(|(_, slot)| slot.startup.ptr_eq(&startup))
            .map(|(generation, _)| *generation)?;

        let weak_host = Arc::downgrade(&self.0);
        let resumed_key = thread_key.clone();
        let ready = self
            .0
            .executor
            .spawn(async move {
                let agent = startup.await?;
                params.insert("sessionId".into(), json!(resumed_key.session_id));
                params.insert(
                    "mcpServers".into(),
                    agent.launch.mcp_servers_for(&agent.initialize_response)?,
                );
                let request = UntypedMessage {
                    method: "session/resume".into(),
                    params: Value::Object(params),
                };
                let response = agent.connection.send_request(request).block_task().await;
                if let Some(host) = Host::upgrade(&weak_host) {
                    match &response {
                        Ok(response) => host.session_resumed(&resumed_key, response),
                        Err(error) => log::warn!(
                            "couldn't resume session {} on {}: {error}",
                            resumed_key.session_id,
                            agent.agent_id
                        ),
                    }
                }
                response.map(|_| agent)
            })
            .shared();
        if let Some(thread) = state.threads.get_mut(thread_key) {
            thread.session = Some(LiveSession {
                generation,
                ready: ready.clone(),
            });
        }
        Some(Ok(ready))
    }

    fn session_resumed(&self, thread_key: &ThreadKey, response: &Value) {
        let now = self.now_utc();
        if let Some(thread) = self.state().threads.get_mut(thread_key) {
            thread.log.record_session_response(response);
            self.0
                .records
                .append(thread_key, LogEntry::SessionResponse, response, now);
        }
        self.refresh_idle_agents();
    }

    /// Resumes a session the Host has no record of, such as one from before
    /// the Host. The agent replays it from the start once, which builds the
    /// record, and the client then gets its replay from the record. The
    /// session gets the launch's MCP servers, not the client's.
    pub(crate) fn resume_from_agent(
        &self,
        client_id: ClientId,
        thread_key: ThreadKey,
        request: UntypedMessage,
        responder: Responder,
    ) {
        let startup = {
            let mut state = self.state();
            // The agent replays a session once: a resume that arrives during
            // the replay gets its own from the record.
            if let Some(waiting) = state.building_records.get_mut(&thread_key) {
                waiting.push(WaitingResume {
                    client_id,
                    request,
                    responder,
                });
                return;
            }
            let startup = self.agent_process(&mut state, &thread_key.agent_id, None, None);
            if startup.is_ok() {
                state
                    .building_records
                    .insert(thread_key.clone(), Vec::new());
                // A replay that failed partway left part of the session
                // behind, which this replay would record again.
                if let Some(thread) = state.threads.get_mut(&thread_key) {
                    thread.log = ThreadLog::default();
                }
                self.0.records.delete_session_log(&thread_key);
            }
            startup
        };
        let startup = match startup {
            Ok(startup) => startup,
            Err(error) => {
                respond(responder, Err(error));
                return;
            }
        };
        self.when_started(startup, move |host, agent| match agent {
            Ok(agent) => {
                host.build_record_from_agent(client_id, thread_key, &agent, request, responder)
            }
            Err(error) => {
                host.record_built(&thread_key, Err(error.clone()));
                respond(responder, Err(error));
            }
        });
    }

    /// Answers the resumes that waited for a session's record: from the
    /// record once it's built, and with the agent's error otherwise.
    fn record_built(&self, thread_key: &ThreadKey, result: Result<(), Error>) {
        let waiting = self
            .state()
            .building_records
            .remove(thread_key)
            .unwrap_or_default();
        for resume in waiting {
            match &result {
                Ok(()) => {
                    if let Some(responder) = self.resume_from_record(
                        resume.client_id,
                        thread_key,
                        resume.request.params(),
                        resume.responder,
                    ) {
                        respond(responder, Err(Error::internal_error()));
                    }
                }
                Err(error) => respond(resume.responder, Err(error.clone())),
            }
        }
    }

    fn build_record_from_agent(
        &self,
        client_id: ClientId,
        thread_key: ThreadKey,
        agent: &Arc<RunningAgent>,
        request: UntypedMessage,
        responder: Responder,
    ) {
        let mut params = request.params().clone();
        let Some(fields) = params.as_object_mut() else {
            self.record_built(&thread_key, Err(Error::invalid_params()));
            respond(responder, Err(Error::invalid_params()));
            return;
        };
        match agent.launch.mcp_servers_for(&agent.initialize_response) {
            Ok(mcp_servers) => {
                fields.insert("mcpServers".into(), mcp_servers);
            }
            Err(error) => {
                let error = Error::from(error);
                self.record_built(&thread_key, Err(error.clone()));
                respond(responder, Err(error));
                return;
            }
        }
        fields.insert("replayFrom".into(), json!({"type": "start"}));
        let location = session_location(request.params());
        let zed_thread_id = records::zed_thread_id(request.params());

        let prepared = agent
            .connection
            .prepare_request(UntypedMessage {
                method: "session/resume".into(),
                params,
            })
            .forward_cancellation_from(responder.cancellation());
        let forwarded = (agent.generation, prepared.id().clone());
        self.state()
            .forwarded_requests
            .insert(forwarded.clone(), (client_id, responder.id().clone()));
        let weak_host = Arc::downgrade(&self.0);
        let registered = prepared.on_receiving_result({
            let forwarded = forwarded.clone();
            let agent = agent.clone();
            let thread_key = thread_key.clone();
            async move |result| {
                let Some(host) = Host::upgrade(&weak_host) else {
                    respond(responder, result);
                    return Ok(());
                };
                host.state().forwarded_requests.remove(&forwarded);
                match result {
                    Ok(response) => {
                        host.record_live_session(
                            thread_key.clone(),
                            location,
                            zed_thread_id,
                            &agent,
                            &response,
                            client_id,
                        );
                        if let Some(responder) = host.resume_from_record(
                            client_id,
                            &thread_key,
                            request.params(),
                            responder,
                        ) {
                            respond(responder, Err(Error::internal_error()));
                        }
                        host.record_built(&thread_key, Ok(()));
                    }
                    Err(error) => {
                        host.record_built(&thread_key, Err(error.clone()));
                        respond(responder, Err(error));
                    }
                }
                host.refresh_idle_agents();
                Ok(())
            }
        });
        if let Err(error) = registered {
            self.state().forwarded_requests.remove(&forwarded);
            log::warn!("couldn't resume a session on {}: {error}", agent.agent_id);
            self.record_built(&thread_key, Err(Error::internal_error()));
        }
    }

    /// Starts the idle timeout of every agent process that just became idle,
    /// and cancels it for every one that's busy again. Called after anything
    /// that can change whether a process is busy.
    pub(crate) fn refresh_idle_agents(&self) {
        let now = self.0.executor.now();
        let mut state = self.state();
        state.lifecycle_changed();
        let busy = state.busy_agents();
        let mut newly_idle = Vec::new();
        for (generation, slot) in &mut state.agents {
            if slot.running().is_none() || busy.contains(generation) {
                slot.idle = None;
            } else if slot.idle.is_none() {
                let idle = IdleSince(now);
                slot.idle = Some(idle);
                newly_idle.push((*generation, idle));
            }
        }
        drop(state);
        for (generation, idle) in newly_idle {
            let weak_host = Arc::downgrade(&self.0);
            let timer = self.0.executor.timer(AGENT_IDLE_TIMEOUT);
            // Detached rather than kept in the slot, because the task removes
            // the slot itself. A stale timer finds its `IdleSince` replaced.
            self.0
                .executor
                .spawn(async move {
                    timer.await;
                    if let Some(host) = Host::upgrade(&weak_host) {
                        host.stop_idle_agent(generation, idle);
                    }
                })
                .detach();
        }
    }

    fn stop_idle_agent(&self, generation: AgentGeneration, idle: IdleSince) {
        let agent = {
            let mut state = self.state();
            let still_idle = state
                .agents
                .get(&generation)
                .is_some_and(|slot| slot.idle == Some(idle))
                && !state.busy_agents().contains(&generation);
            if !still_idle {
                return;
            }
            state
                .agents
                .remove(&generation)
                .and_then(|slot| slot.running().cloned())
        };
        if let Some(agent) = agent {
            log::info!(
                "stopping {} after {AGENT_IDLE_TIMEOUT:?} unused",
                agent.agent_id
            );
            agent.stop();
        }
        self.forget_agent(generation);
    }
}

impl HostState {
    /// Agent processes that run a Thread that's running, waiting, Attached or
    /// being resumed, or that have a client's request in flight.
    fn busy_agents(&self) -> HashSet<AgentGeneration> {
        let mut busy = self
            .forwarded_requests
            .keys()
            .map(|(generation, _)| *generation)
            .collect::<HashSet<_>>();
        for (thread_key, thread) in &self.threads {
            if let Some(session) = &thread.session
                && (!thread.attached.is_empty()
                    || keeps_agent_running(
                        thread.status_notification(&thread_key.session_id).status,
                    )
                    || session.ready.peek().is_none())
            {
                busy.insert(session.generation);
            }
        }
        busy.extend(self.agents_sending_queued_messages());
        busy
    }
}
