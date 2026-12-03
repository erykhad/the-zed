//! The Host's side of ACP. Toward each Paired Device the Host acts as an ACP
//! agent, and each Thread is an ACP session (ADR 0002).

use std::path::PathBuf;

use agent_client_protocol::{
    Agent, Client, ConnectTo, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse,
    schema::ProtocolVersion,
    v1::{self, schema as acp},
};
use futures::channel::{mpsc, oneshot};
use gpui::App;
use release_channel::AppVersion;
use serde::{Deserialize, Serialize};

use crate::threads::ThreadStatus;

/// The Host's end of a device connection, for sending notifications.
pub(crate) type DeviceConnectionTo = v1::ConnectionTo<Client>;

/// `_zed/thread_status`: a Thread's status changed. Sent for every Thread a device can list,
/// whether or not the device loaded it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonRpcNotification)]
#[notification(method = "_zed/thread_status")]
#[serde(rename_all = "camelCase")]
pub struct ThreadStatusNotification {
    pub session_id: acp::SessionId,
    pub status: ThreadStatus,
}

/// `_zed/changed_files`: the files a Thread has changed that nobody has kept or rejected yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_zed/changed_files", response = ChangedFilesResponse)]
#[serde(rename_all = "camelCase")]
pub struct ChangedFilesRequest {
    pub session_id: acp::SessionId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonRpcResponse)]
#[serde(rename_all = "camelCase")]
pub struct ChangedFilesResponse {
    pub files: Vec<ChangedFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangedFile {
    pub path: PathBuf,
    pub lines_added: u32,
    pub lines_removed: u32,
}

/// `_zed/message_queue`: the messages waiting in a Thread's queue, sent to each device that
/// loaded the Thread when it loads and whenever the queue changes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonRpcNotification)]
#[notification(method = "_zed/message_queue")]
#[serde(rename_all = "camelCase")]
pub struct MessageQueueNotification {
    pub session_id: acp::SessionId,
    pub messages: Vec<QueuedMessage>,
    /// Whether the queue waits for the user instead of sending when the turn ends, for example
    /// after the Thread was stopped.
    pub paused: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueuedMessage {
    /// Unique within the Thread's queue.
    pub id: u64,
    pub content: Vec<acp::ContentBlock>,
}

/// `_zed/permission_withdrawn`: a permission request the Host sent this device was answered
/// elsewhere, or no longer needs an answer. The device should stop showing it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonRpcNotification)]
#[notification(method = "_zed/permission_withdrawn")]
#[serde(rename_all = "camelCase")]
pub struct PermissionWithdrawnNotification {
    pub session_id: acp::SessionId,
    pub tool_call_id: acp::ToolCallId,
    /// Matches `_meta.zed.requestId` of the withdrawn `session/request_permission`.
    pub request_id: String,
}

/// `_zed/projects`: every Project Zed knows, where a device can start a Thread.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_zed/projects", response = ProjectsResponse)]
#[serde(rename_all = "camelCase")]
pub struct ProjectsRequest {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonRpcResponse)]
#[serde(rename_all = "camelCase")]
pub struct ProjectsResponse {
    pub projects: Vec<KnownProject>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnownProject {
    /// Pass it as `_meta.zed.projectId` to `session/new` to start a Thread in this Project.
    pub id: String,
    pub name: String,
    /// The Project's folders. On a remote host, they're paths on that host.
    pub paths: Vec<PathBuf>,
    pub remote: Option<RemoteHost>,
    /// Set when the Project is on a remote computer that Zed can't reach now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<UnavailableProject>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteHost {
    pub kind: RemoteKind,
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteKind {
    Ssh,
    Wsl,
    Docker,
    /// A kind of remote computer this version of the API doesn't name.
    Other,
}

/// Why a remote Project can't be reached now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnavailableProject {
    pub reason: UnavailableReason,
    /// Written for the user.
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnavailableReason {
    /// Reconnecting needs a password or passphrase, which only the computer can give.
    NeedsAuthentication,
    /// A window lost its connection to the remote computer and stopped reconnecting.
    Disconnected,
    /// A window is reconnecting to the remote computer.
    Reconnecting,
}

/// `_zed/agents`: the agents a device can start a Thread with.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_zed/agents", response = AgentsResponse)]
#[serde(rename_all = "camelCase")]
pub struct AgentsRequest {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonRpcResponse)]
#[serde(rename_all = "camelCase")]
pub struct AgentsResponse {
    pub agents: Vec<AvailableAgent>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AvailableAgent {
    /// Pass it as `_meta.zed.agent` to `session/new` to start a Thread with this agent.
    pub id: String,
    pub name: String,
}

/// A device's request, handed to the foreground, where the Host's entities live.
pub(crate) enum DeviceRequest {
    ListSessions(
        acp::ListSessionsRequest,
        v1::Responder<acp::ListSessionsResponse>,
    ),
    LoadSession(
        acp::LoadSessionRequest,
        v1::Responder<acp::LoadSessionResponse>,
    ),
    CloseSession(
        acp::CloseSessionRequest,
        v1::Responder<acp::CloseSessionResponse>,
    ),
    ChangedFiles(ChangedFilesRequest, v1::Responder<ChangedFilesResponse>),
    Prompt(acp::PromptRequest, v1::Responder<acp::PromptResponse>),
    Cancel(acp::CancelNotification),
    Projects(v1::Responder<ProjectsResponse>),
    Agents(v1::Responder<AgentsResponse>),
    NewSession(
        acp::NewSessionRequest,
        v1::Responder<acp::NewSessionResponse>,
    ),
    SetConfigOption(
        acp::SetSessionConfigOptionRequest,
        v1::Responder<acp::SetSessionConfigOptionResponse>,
    ),
}

impl DeviceRequest {
    fn reject(self) {
        let error =
            agent_client_protocol::Error::internal_error().data("the Host is shutting down");
        let result = match self {
            Self::ListSessions(_, responder) => responder.respond_with_error(error),
            Self::LoadSession(_, responder) => responder.respond_with_error(error),
            Self::CloseSession(_, responder) => responder.respond_with_error(error),
            Self::ChangedFiles(_, responder) => responder.respond_with_error(error),
            Self::Prompt(_, responder) => responder.respond_with_error(error),
            Self::Cancel(_) => Ok(()),
            Self::Projects(responder) => responder.respond_with_error(error),
            Self::Agents(responder) => responder.respond_with_error(error),
            Self::NewSession(_, responder) => responder.respond_with_error(error),
            Self::SetConfigOption(_, responder) => responder.respond_with_error(error),
        };
        if let Err(error) = result {
            log::debug!("Couldn't reject a Paired Device request: {error:?}");
        }
    }
}

fn forward(requests: &mpsc::UnboundedSender<DeviceRequest>, request: DeviceRequest) {
    if let Err(error) = requests.unbounded_send(request) {
        error.into_inner().reject();
    }
}

/// How the Host introduces itself in its `initialize` response.
pub(crate) fn host_info(host_name: Option<String>, cx: &App) -> acp::Implementation {
    acp::Implementation::new("zed", AppVersion::global(cx).to_string()).title(host_name)
}

/// Answers one device's ACP requests until the connection closes. Requests that need the Host's
/// entities go to `requests`; `connection` receives the handle for sending notifications.
pub(crate) async fn serve(
    transport: impl ConnectTo<Agent> + 'static,
    host_info: acp::Implementation,
    requests: mpsc::UnboundedSender<DeviceRequest>,
    connection: oneshot::Sender<DeviceConnectionTo>,
) -> agent_client_protocol::Result<()> {
    Agent
        .v1()
        .name("zed-paired-device-host")
        .on_receive_request(
            async move |_request: acp::InitializeRequest, responder, _connection| {
                // Paired Devices run no tools themselves, so the Host ignores
                // their client capabilities.
                responder.respond(
                    acp::InitializeResponse::new(ProtocolVersion::V1)
                        .agent_capabilities(
                            acp::AgentCapabilities::new()
                                .load_session(true)
                                .session_capabilities(
                                    acp::SessionCapabilities::new()
                                        .list(acp::SessionListCapabilities::new())
                                        .close(acp::SessionCloseCapabilities::new()),
                                ),
                        )
                        .agent_info(host_info.clone()),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let requests = requests.clone();
                async move |request: acp::ListSessionsRequest, responder, _connection| {
                    forward(&requests, DeviceRequest::ListSessions(request, responder));
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let requests = requests.clone();
                async move |request: acp::LoadSessionRequest, responder, _connection| {
                    forward(&requests, DeviceRequest::LoadSession(request, responder));
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let requests = requests.clone();
                async move |request: acp::CloseSessionRequest, responder, _connection| {
                    forward(&requests, DeviceRequest::CloseSession(request, responder));
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let requests = requests.clone();
                async move |request: ChangedFilesRequest, responder, _connection| {
                    forward(&requests, DeviceRequest::ChangedFiles(request, responder));
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let requests = requests.clone();
                async move |request: acp::PromptRequest, responder, _connection| {
                    forward(&requests, DeviceRequest::Prompt(request, responder));
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let requests = requests.clone();
                async move |_request: ProjectsRequest, responder, _connection| {
                    forward(&requests, DeviceRequest::Projects(responder));
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let requests = requests.clone();
                async move |_request: AgentsRequest, responder, _connection| {
                    forward(&requests, DeviceRequest::Agents(responder));
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let requests = requests.clone();
                async move |request: acp::NewSessionRequest, responder, _connection| {
                    forward(&requests, DeviceRequest::NewSession(request, responder));
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let requests = requests.clone();
                async move |request: acp::SetSessionConfigOptionRequest, responder, _connection| {
                    forward(
                        &requests,
                        DeviceRequest::SetConfigOption(request, responder),
                    );
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |notification: acp::CancelNotification, _connection| {
                forward(&requests, DeviceRequest::Cancel(notification));
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_with(transport, async move |device: DeviceConnectionTo| {
            if connection.send(device.clone()).is_err() {
                log::debug!("The Host stopped serving a Paired Device before it connected");
            }
            device.into_raw().incoming_closed().await;
            Ok(())
        })
        .await
}
