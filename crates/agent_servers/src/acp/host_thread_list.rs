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

use host::{ArchiveThreadRequest, HostNotice, RenameThreadRequest, zed_meta};
pub use host::{HostVersion, ListedThread};
use serde::Serialize;

/// The Host's list of its Threads.
pub struct HostThreads {
    pub threads: Vec<ListedThread>,
    /// Whether Zed could read every Thread listed. A list missing some
    /// doesn't show which Threads are gone from the Host.
    pub complete: bool,
}

pub enum HostThreadListEvent {
    /// A Thread was created, or its status, title, archived state or other
    /// listed fields changed.
    Changed(ListedThread),
    /// A Thread was deleted.
    Removed {
        agent_id: AgentId,
        session_id: acp::SessionId,
    },
    /// Something about the Host itself to tell the user.
    Notice(HostNotice),
    /// The connection to the Host ended.
    Closed,
}

pub struct HostThreadListConnection {
    connection: ConnectionTo<Agent>,
    initialize_response: acp::InitializeResponse,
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
) -> Option<
    Task<
        Result<(
            HostThreadListConnection,
            async_channel::Receiver<HostThreadListEvent>,
        )>,
    >,
> {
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
) -> Result<(
    HostThreadListConnection,
    async_channel::Receiver<HostThreadListEvent>,
)> {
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
                                .log_err();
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
                            .log_err();
                    }
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_notification(
            {
                let events_tx = events_tx.clone();
                async move |notification: host::HostNoticeNotification, _connection| {
                    events_tx
                        .try_send(HostThreadListEvent::Notice(notification.notice))
                        .log_err();
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_with(transport, async move |connection| {
            if connection_tx.send(connection.clone()).is_err() {
                log::debug!("nothing waits for the Host's Thread list anymore");
            }
            connection.incoming_closed().await;
            Ok(())
        });
    let io = cx.foreground_executor().spawn(async move {
        if let Err(error) = io.await {
            log::info!("Host Thread list connection ended: {error}");
        }
        events_tx.try_send(HostThreadListEvent::Closed).log_err();
    });
    let connection = connection_rx
        .await
        .context("The Host connection closed while starting")?;
    let request = acp::InitializeRequest::new(ProtocolVersion::V2, info)
        .meta(zed_meta::meta(zed_meta::THREAD_LIST, true));
    let initialize_response = match connection
        .send_initialize(request)
        .block_task()
        .await
        .map_err(map_acp_error)
        .context("The Host can't list its Threads")?
    {
        InitializeOutcome::Initialized(response) => *response,
        outcome => return Err(anyhow!("The Host answered unexpectedly: {outcome:?}")),
    };
    Ok((
        HostThreadListConnection {
            connection,
            initialize_response,
            _io: io,
            _process: process,
        },
        events,
    ))
}

impl HostThreadListConnection {
    /// The Host's own id: the same for every connection to one Host, so one
    /// machine reached through several connections is one Host. `None` for a
    /// Host from before it was reported.
    pub fn host_id(&self) -> Option<host::HostId> {
        host::host_id_from_initialize_response(&self.initialize_response)
    }

    /// Which version the Host runs, `None` for a Host from before it was
    /// reported.
    pub fn host_version(&self) -> Option<HostVersion> {
        HostVersion::from_initialize_response(&self.initialize_response)
    }

    /// Asks the Host to exit as soon as no Thread is running or waiting.
    /// Zed then Attaches again through `remote_server attach`, which starts
    /// the newest version installed.
    pub fn restart_when_idle(&self) -> impl Future<Output = Result<()>> + use<> {
        let response = request(&self.connection, host::RESTART_WHEN_IDLE_METHOD, json!({}));
        async move { response.await.map(|_| ()) }
    }

    /// Every Thread on the Host, without replaying any. Fails unless every
    /// page of the list arrived.
    pub fn list(&self) -> impl Future<Output = Result<HostThreads>> + use<> {
        let connection = self.connection.clone();
        async move {
            let mut threads = Vec::new();
            let mut complete = true;
            let mut cursor = None::<String>;
            loop {
                let params = match &cursor {
                    Some(cursor) => json!({ "cursor": cursor }),
                    None => json!({}),
                };
                let response =
                    request(&connection, acp::AGENT_METHOD_NAMES.session_list, params).await?;
                let sessions = response
                    .get("sessions")
                    .and_then(Value::as_array)
                    .context("The Host's Thread list has no sessions")?;
                for session in sessions {
                    match ListedThread::from_value(session.clone()) {
                        Ok(thread) => threads.push(thread),
                        Err(error) => {
                            log::warn!("ignoring a Thread Zed can't read: {error}");
                            complete = false;
                        }
                    }
                }
                match response.get("nextCursor").and_then(Value::as_str) {
                    Some(next_cursor) => cursor = Some(next_cursor.to_string()),
                    None => return Ok(HostThreads { threads, complete }),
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
        let request = RenameThreadRequest {
            session_id: session_id.clone(),
            title,
        };
        self.change_thread(agent_id, host::RENAME_THREAD_METHOD, request)
    }

    pub fn set_archived(
        &self,
        agent_id: &AgentId,
        session_id: &acp::SessionId,
        archived: bool,
    ) -> impl Future<Output = Result<()>> + use<> {
        let request = ArchiveThreadRequest {
            session_id: session_id.clone(),
            archived,
        };
        self.change_thread(agent_id, host::ARCHIVE_THREAD_METHOD, request)
    }

    /// Sends one of an agent's per-Thread requests, which a Thread list
    /// client sends with the Thread's agent under `agent`.
    fn change_thread<Params: Serialize>(
        &self,
        agent_id: &AgentId,
        method: &'static str,
        params: Params,
    ) -> impl Future<Output = Result<()>> + use<Params> {
        let response = serde_json::to_value(params)
            .map_err(anyhow::Error::from)
            .map(|mut params| {
                if let Some(fields) = params.as_object_mut() {
                    fields.insert("agent".into(), agent_id.0.as_ref().into());
                }
                request(&self.connection, method, params)
            });
        async move { response?.await.map(|_| ()) }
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
