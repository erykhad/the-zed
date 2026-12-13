//! A Zed app's Thread list connection to a remote's Host (ADR 0012): what
//! the sidebar shows of a remote project. It Attaches to no agent and never
//! replays a Thread. It lists every Thread on the Host with its status, and
//! the Host tells it whenever one is created or changes.

use super::{AcpV2Connection, HostTarget, host_target, map_acp_error, transport};
use agent_client_protocol::{
    Agent, Client, ConnectTo, Lines, UntypedMessage,
    schema::ProtocolVersion,
    v2::{ConnectionTo, InitializeOutcome, schema as acp},
};
use anyhow::{Context as _, Result, anyhow};
use futures::channel::oneshot;
use gpui::{App, AppContext as _, AsyncApp, Entity, Task};
use project::{AgentId, Project};
use serde_json::{Value, json};
use std::future::Future;
use util::ResultExt as _;

pub use host::ListedThread;

pub enum HostThreadListEvent {
    /// A Thread was created, or its status, title, archived state or other
    /// listed fields changed.
    Changed(ListedThread),
    /// A Thread was deleted.
    Removed {
        agent_id: AgentId,
        session_id: acp::SessionId,
    },
    /// The connection to the Host ended.
    Closed,
}

pub struct HostThreadList {
    connection: ConnectionTo<Agent>,
    _io: Task<()>,
    _process: Option<HostProcess>,
}

struct HostProcess {
    _child: transport::OwnedChild,
    _stderr: Task<()>,
}

/// Opens the project's Thread list connection, or `None` for a project
/// without a Host. Events come until `Closed`.
pub fn connect_host_thread_list(
    project: &Entity<Project>,
    cx: &mut App,
) -> Option<Task<Result<(HostThreadList, async_channel::Receiver<HostThreadListEvent>)>>> {
    let target = host_target(project, cx)?;
    let info = AcpV2Connection::client_info(cx);
    Some(cx.spawn(async move |cx| match target? {
        HostTarget::Process(template) => {
            let transport::StdioProcess {
                child,
                incoming,
                outgoing,
                stderr,
                ..
            } = transport::spawn_host_attach(template)?;
            let process = HostProcess {
                _child: transport::OwnedChild(child),
                _stderr: cx.background_spawn(async move {
                    stderr.await.log_err();
                }),
            };
            connect(Lines::new(outgoing, incoming), Some(process), info, cx).await
        }
        HostTarget::InMemory(transport) => connect(transport, None, info, cx).await,
    }))
}

async fn connect(
    transport: impl ConnectTo<Client> + 'static,
    process: Option<HostProcess>,
    info: acp::Implementation,
    cx: &mut AsyncApp,
) -> Result<(HostThreadList, async_channel::Receiver<HostThreadListEvent>)> {
    let (events_tx, events) = async_channel::unbounded();
    let (connection_tx, connection_rx) = oneshot::channel();
    let io = Client
        .v2()
        .name("zed-thread-list")
        .on_receive_notification(
            {
                let events_tx = events_tx.clone();
                async move |notification: host::ThreadRecordNotification, _connection| {
                    match ListedThread::from_value(notification.session) {
                        Ok(thread) => {
                            events_tx
                                .try_send(HostThreadListEvent::Changed(thread))
                                .ok();
                        }
                        Err(error) => log::warn!("ignoring a Thread Zed can't read: {error}"),
                    }
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_notification(
            {
                let events_tx = events_tx.clone();
                async move |notification: host::ThreadRemovedNotification, _connection| {
                    if let Some(agent) = notification.agent {
                        events_tx
                            .try_send(HostThreadListEvent::Removed {
                                agent_id: AgentId::new(agent),
                                session_id: notification.session_id,
                            })
                            .ok();
                    }
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_with(transport, async move |connection| {
            connection_tx.send(connection.clone()).ok();
            connection.incoming_closed().await;
            Ok(())
        });
    let io = cx.foreground_executor().spawn(async move {
        if let Err(error) = io.await {
            log::info!("Host Thread list connection ended: {error}");
        }
        events_tx.try_send(HostThreadListEvent::Closed).ok();
    });
    let connection = connection_rx
        .await
        .context("The Host connection closed while starting")?;
    let request = acp::InitializeRequest::new(ProtocolVersion::V2, info).meta(
        acp::Meta::from_iter([("zed".to_owned(), json!({ "threadList": true }))]),
    );
    match connection
        .send_initialize(request)
        .block_task()
        .await
        .map_err(map_acp_error)
        .context("The Host can't list its Threads")?
    {
        InitializeOutcome::Initialized(_) => {}
        outcome => return Err(anyhow!("The Host answered unexpectedly: {outcome:?}")),
    }
    Ok((
        HostThreadList {
            connection,
            _io: io,
            _process: process,
        },
        events,
    ))
}

impl HostThreadList {
    /// Every Thread on the Host, without replaying any. Fails unless every
    /// page of the list arrived.
    pub fn list(&self) -> impl Future<Output = Result<Vec<ListedThread>>> + use<> {
        let connection = self.connection.clone();
        async move {
            let mut threads = Vec::new();
            let mut cursor = None::<String>;
            loop {
                let params = match &cursor {
                    Some(cursor) => json!({ "cursor": cursor }),
                    None => json!({}),
                };
                let response = request(&connection, "session/list", params).await?;
                let sessions = response
                    .get("sessions")
                    .and_then(Value::as_array)
                    .context("The Host's Thread list has no sessions")?;
                threads.extend(sessions.iter().filter_map(|session| {
                    ListedThread::from_value(session.clone())
                        .map_err(|error| anyhow!("ignoring a Thread Zed can't read: {error}"))
                        .log_err()
                }));
                match response.get("nextCursor").and_then(Value::as_str) {
                    Some(next_cursor) => cursor = Some(next_cursor.to_string()),
                    None => return Ok(threads),
                }
            }
        }
    }

    /// Renames a Thread for every Zed app. `None` brings back the agent's
    /// own title.
    pub fn rename(
        &self,
        agent_id: &AgentId,
        session_id: &acp::SessionId,
        title: Option<String>,
    ) -> impl Future<Output = Result<()>> + use<> {
        let response = request(
            &self.connection,
            host::RENAME_THREAD_METHOD,
            json!({ "agent": agent_id.0.as_ref(), "sessionId": session_id, "title": title }),
        );
        async move { response.await.map(|_| ()) }
    }

    pub fn set_archived(
        &self,
        agent_id: &AgentId,
        session_id: &acp::SessionId,
        archived: bool,
    ) -> impl Future<Output = Result<()>> + use<> {
        let response = request(
            &self.connection,
            host::ARCHIVE_THREAD_METHOD,
            json!({ "agent": agent_id.0.as_ref(), "sessionId": session_id, "archived": archived }),
        );
        async move { response.await.map(|_| ()) }
    }
}

fn request(
    connection: &ConnectionTo<Agent>,
    method: &str,
    params: Value,
) -> impl Future<Output = Result<Value>> + use<> {
    let response = UntypedMessage::new(method, params)
        .map_err(map_acp_error)
        .map(|request| connection.send_request(request).block_task());
    async move { response?.await.map_err(map_acp_error) }
}
