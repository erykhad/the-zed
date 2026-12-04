//! Seam tests: what a Paired Device can reach on the Host. Each test plays
//! the phone, pairing through the Host and talking ACP over an in-memory
//! channel.

use acp_thread::{
    AcpThread, AgentConnection, AgentModelId, AgentModelInfo, AgentModelList, AgentModelSelector,
    AgentSessionConfigOptions, AgentSessionModes, StubAgentConnection,
};
use agent::{SiblingThreadHost as _, SiblingThreadRequest};
use agent_client_protocol::{
    Agent, Channel, Client, ErrorCode, JsonRpcRequest, schema::ProtocolVersion, v1::schema as acp,
    v2::schema as acp_v2,
};
use agent_servers::AgentServer;
use agent_ui::{
    HostThreads, ThreadId,
    test_support::StubAgentServer,
    thread_metadata_store::{ThreadMetadata, ThreadMetadataStore},
};
use chrono::Utc;
use collections::HashMap;
use credentials_provider::test_support::FakeCredentialsProvider;
use futures::channel::oneshot;
use gpui::{
    App, AppContext as _, Entity, SharedString, Task, TestAppContext, UpdateGlobal as _,
    VisualTestContext,
};
use project::{AgentId, Project, WorktreePaths};
use remote::{RemoteConnectionOptions, SshConnectionOptions};
use remote_connection::InteractiveAuthRequired;
use serde_json::json;
use settings::SettingsStore;
use std::{
    any::Any,
    net::{IpAddr, Ipv4Addr},
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use util::{path, path_list::PathList};
use workspace::{AppState, OpenResult, RecentWorkspace, SerializedWorkspaceLocation, WorkspaceId};
use zed_credentials_provider::ZedCredentialsProvider;

use crate::{
    AgentsRequest, AuthKey, AvailableAgent, ChangedFile, ChangedFilesRequest, ConnectionRejected,
    Event, FakeTailscale, Host, KnownProject, MessageQueueNotification, OAuthClient,
    PAIRED_DEVICE_TAG, PAIRING_CODE_LIFETIME, PAIRING_PAYLOAD_VERSION, PairedDevicesDb,
    PairingError, PairingRequest, PairingResponse, PairingSession, PairingState,
    PermissionWithdrawnNotification, ProjectsRequest, QueuedMessage, REMOTE_PROJECT_UNAVAILABLE,
    RemoteHost, RemoteKind, TailnetIdentity, TailscaleSetup, TailscaleStatus, ThreadStatus,
    ThreadStatusNotification, UnavailableProject, UnavailableReason,
    projects::ProjectLocation,
    sibling_threads::{HostSiblingThreads, NEW_WORKTREE_NEEDS_A_WINDOW},
};

fn identity() -> TailnetIdentity {
    TailnetIdentity {
        host_name: "studio".into(),
        ipv4: Ipv4Addr::new(100, 101, 102, 103),
        magic_dns_name: Some("studio.tail1234.ts.net".into()),
    }
}

fn oauth_client() -> OAuthClient {
    OAuthClient {
        client_id: "client-id".into(),
        client_secret: "tskey-client-secret".into(),
    }
}

/// A running Tailscale whose tailnet accepts [`oauth_client`], and a
/// credential store that holds `stored_client`, as after the setup.
async fn tailnet(
    stored_client: Option<OAuthClient>,
    cx: &mut TestAppContext,
) -> (Arc<FakeTailscale>, Arc<FakeCredentialsProvider>) {
    let tailscale = FakeTailscale::new(TailscaleStatus::Running(identity()));
    tailscale.set_oauth_client(oauth_client());
    let credentials = Arc::new(FakeCredentialsProvider::default());
    cx.update(|cx| cx.set_global(ZedCredentialsProvider(credentials.clone())));
    if let Some(client) = stored_client {
        cx.update(|cx| cx.spawn(async move |cx| client.store(cx).await))
            .await
            .expect("the client should be stored");
    }
    (tailscale, credentials)
}

async fn new_host(
    db_name: &'static str,
    cx: &mut TestAppContext,
) -> (Entity<Host>, Arc<FakeTailscale>, PairedDevicesDb) {
    let (host, tailscale, db, _credentials) =
        new_host_with_client(db_name, Some(oauth_client()), cx).await;
    (host, tailscale, db)
}

async fn new_host_with_client(
    db_name: &'static str,
    stored_client: Option<OAuthClient>,
    cx: &mut TestAppContext,
) -> (
    Entity<Host>,
    Arc<FakeTailscale>,
    PairedDevicesDb,
    Arc<FakeCredentialsProvider>,
) {
    cx.update(|cx| {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);
    });
    let (tailscale, credentials) = tailnet(stored_client, cx).await;
    let db = PairedDevicesDb::open_test_db(db_name).await;
    let host = cx.new(|cx| Host::new_without_listener(tailscale.clone(), db.clone(), cx));
    (host, tailscale, db, credentials)
}

/// Opens the Pair a Device dialog's session and reads its QR payload, as the
/// phone's camera would.
fn start_pairing(
    host: &Entity<Host>,
    cx: &mut TestAppContext,
) -> (Entity<PairingSession>, serde_json::Value) {
    let session = host
        .update(cx, |host, cx| host.start_pairing(cx))
        .expect("Pairing should start");
    cx.run_until_parked();
    let payload = host
        .read_with(cx, |host, cx| host.pairing_payload(&session, cx))
        .expect("Tailscale is running, so the QR code should be ready");
    let payload = serde_json::to_value(payload).expect("the payload should serialize");
    (session, payload)
}

fn pair(
    host: &Entity<Host>,
    pairing_code: &str,
    cx: &mut TestAppContext,
) -> Task<Result<PairingResponse, PairingError>> {
    host.update(cx, |host, cx| {
        host.pair(
            PairingRequest {
                pairing_code: pairing_code.to_string(),
                device_name: "Pixel".into(),
                push_token: Some("push-token".into()),
            },
            cx,
        )
    })
}

/// What the Host pushed to a device.
#[derive(Clone, Debug, PartialEq)]
enum DeviceNotification {
    Session(acp::SessionNotification),
    ThreadStatus(ThreadStatusNotification),
    MessageQueue(MessageQueueNotification),
    PermissionWithdrawn(PermissionWithdrawnNotification),
}

type PermissionPrompt = (
    acp::RequestPermissionRequest,
    agent_client_protocol::v1::Responder<acp::RequestPermissionResponse>,
);

/// The phone's end of a device connection.
struct TestDevice {
    connection: agent_client_protocol::v1::ConnectionTo<Agent>,
    closed: Arc<AtomicBool>,
    notifications: Arc<parking_lot::Mutex<Vec<DeviceNotification>>>,
    permission_prompts: Arc<parking_lot::Mutex<Vec<PermissionPrompt>>>,
    _task: Task<Result<(), agent_client_protocol::Error>>,
}

impl TestDevice {
    async fn connect(
        host: &Entity<Host>,
        authorization: Option<&str>,
        cx: &mut TestAppContext,
    ) -> Result<Self, ConnectionRejected> {
        let (device_transport, host_transport) = Channel::duplex();
        host.update(cx, |host, cx| {
            host.connect(authorization, host_transport, cx)
        })?;

        let closed = Arc::new(AtomicBool::new(false));
        let notifications = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let permission_prompts = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let (connection_tx, connection_rx) = oneshot::channel();
        let task = cx.background_spawn({
            let closed = closed.clone();
            Client
                .v1()
                .on_receive_notification(
                    {
                        let notifications = notifications.clone();
                        async move |notification: acp::SessionNotification, _connection| {
                            notifications
                                .lock()
                                .push(DeviceNotification::Session(notification));
                            Ok(())
                        }
                    },
                    agent_client_protocol::on_receive_notification!(),
                )
                .on_receive_notification(
                    {
                        let notifications = notifications.clone();
                        async move |notification: ThreadStatusNotification, _connection| {
                            notifications
                                .lock()
                                .push(DeviceNotification::ThreadStatus(notification));
                            Ok(())
                        }
                    },
                    agent_client_protocol::on_receive_notification!(),
                )
                .on_receive_notification(
                    {
                        let notifications = notifications.clone();
                        async move |notification: MessageQueueNotification, _connection| {
                            notifications
                                .lock()
                                .push(DeviceNotification::MessageQueue(notification));
                            Ok(())
                        }
                    },
                    agent_client_protocol::on_receive_notification!(),
                )
                .on_receive_notification(
                    {
                        let notifications = notifications.clone();
                        async move |notification: PermissionWithdrawnNotification, _connection| {
                            notifications
                                .lock()
                                .push(DeviceNotification::PermissionWithdrawn(notification));
                            Ok(())
                        }
                    },
                    agent_client_protocol::on_receive_notification!(),
                )
                .on_receive_request(
                    {
                        let permission_prompts = permission_prompts.clone();
                        async move |request: acp::RequestPermissionRequest,
                                    responder,
                                    _connection| {
                            permission_prompts.lock().push((request, responder));
                            Ok(())
                        }
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_with(device_transport, async move |connection| {
                    let raw_connection = connection.clone().into_raw();
                    connection_tx.send(connection).ok();
                    raw_connection.incoming_closed().await;
                    closed.store(true, Ordering::SeqCst);
                    Ok(())
                })
        });
        let connection = connection_rx
            .await
            .expect("the device should get a connection handle");
        Ok(Self {
            connection,
            closed,
            notifications,
            permission_prompts,
            _task: task,
        })
    }

    async fn initialize(&self) -> Result<acp::InitializeResponse, agent_client_protocol::Error> {
        self.request(acp::InitializeRequest::new(ProtocolVersion::V1))
            .await
    }

    async fn request<Request: JsonRpcRequest>(
        &self,
        request: Request,
    ) -> Result<Request::Response, agent_client_protocol::Error> {
        self.connection.send_request(request).block_task().await
    }

    /// Sends a request whose response comes later, such as a prompt that runs a turn.
    fn start_request<Request: JsonRpcRequest>(
        &self,
        request: Request,
        cx: &mut TestAppContext,
    ) -> Task<Result<Request::Response, agent_client_protocol::Error>>
    where
        Request::Response: Send + 'static,
    {
        let response = self.connection.send_request(request).block_task();
        let task = cx.background_spawn(response);
        cx.run_until_parked();
        task
    }

    fn take_permission_prompts(&self) -> Vec<PermissionPrompt> {
        std::mem::take(&mut *self.permission_prompts.lock())
    }

    /// The `_zed/message_queue` notifications received for `session_id`, taking them.
    fn take_queue_updates(&self, session_id: &acp::SessionId) -> Vec<MessageQueueNotification> {
        let mut notifications = self.notifications.lock();
        let mut updates = Vec::new();
        notifications.retain(|notification| match notification {
            DeviceNotification::MessageQueue(update) if &update.session_id == session_id => {
                updates.push(update.clone());
                false
            }
            _ => true,
        });
        updates
    }

    fn take_withdrawals(&self) -> Vec<PermissionWithdrawnNotification> {
        let mut notifications = self.notifications.lock();
        let mut withdrawals = Vec::new();
        notifications.retain(|notification| match notification {
            DeviceNotification::PermissionWithdrawn(withdrawal) => {
                withdrawals.push(withdrawal.clone());
                false
            }
            _ => true,
        });
        withdrawals
    }

    fn take_notifications(&self) -> Vec<DeviceNotification> {
        std::mem::take(&mut *self.notifications.lock())
    }

    /// The session updates received for `session_id`, taking them.
    fn take_session_updates(&self, session_id: &acp::SessionId) -> Vec<acp::SessionUpdate> {
        let mut notifications = self.notifications.lock();
        let mut updates = Vec::new();
        notifications.retain(|notification| match notification {
            DeviceNotification::Session(notification) if &notification.session_id == session_id => {
                updates.push(notification.update.clone());
                false
            }
            _ => true,
        });
        updates
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
}

fn bearer(response: &PairingResponse) -> String {
    format!("Bearer {}", response.device_token)
}

#[gpui::test]
async fn test_device_pairs_and_gets_an_acp_handshake(cx: &mut TestAppContext) {
    let (host, _tailscale, _db) = new_host("test_device_pairs_and_gets_an_acp_handshake", cx).await;
    let events = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let _subscription = cx.update({
        let events = events.clone();
        |cx| {
            cx.subscribe(&host, move |_, event: &Event, _| {
                events.lock().push(event.clone());
            })
        }
    });

    let (session, payload) = start_pairing(&host, cx);
    let pairing_code = payload["pairing_code"]
        .as_str()
        .expect("the payload should have a pairing code")
        .to_string();
    assert_eq!(
        payload,
        serde_json::json!({
            "version": PAIRING_PAYLOAD_VERSION,
            "host_name": "studio",
            "tailnet_ipv4": "100.101.102.103",
            "magic_dns_name": "studio.tail1234.ts.net",
            "port": 43210,
            "pairing_code": pairing_code,
            "tailscale_auth_key": "tskey-auth-k1CNTRL-secret",
        })
    );

    let response = pair(&host, &pairing_code, cx)
        .await
        .expect("a fresh code should pair");
    host.read_with(cx, |host, _| {
        assert!(host.has_paired_devices());
        let names = host
            .paired_devices()
            .map(|device| device.name.clone())
            .collect::<Vec<_>>();
        assert_eq!(names, ["Pixel"]);
    });
    assert!(matches!(
        session.read_with(cx, |session, _| session.state().clone()),
        PairingState::Paired(device) if device.name == "Pixel"
    ));
    assert!(matches!(
        events.lock().as_slice(),
        [Event::PairedDevicesChanged]
    ));

    let device = TestDevice::connect(&host, Some(&bearer(&response)), cx)
        .await
        .expect("a paired device should connect");
    let initialize = device
        .initialize()
        .await
        .expect("the Host should answer the handshake");
    assert_eq!(initialize.protocol_version, ProtocolVersion::V1);
    assert_eq!(
        initialize
            .agent_info
            .and_then(|agent_info| agent_info.title),
        Some("studio".to_string())
    );
}

#[gpui::test]
async fn test_pairing_code_works_once(cx: &mut TestAppContext) {
    let (host, _tailscale, _db) = new_host("test_pairing_code_works_once", cx).await;
    let (_session, payload) = start_pairing(&host, cx);
    let pairing_code = payload["pairing_code"].as_str().unwrap_or_default();
    let mut wrong_code = pairing_code.to_string();
    let last = if wrong_code.ends_with('A') { "B" } else { "A" };
    wrong_code.replace_range(wrong_code.len() - 1.., last);

    let wrong = pair(&host, &wrong_code, cx).await;
    assert!(matches!(wrong, Err(PairingError::InvalidCode)));
    pair(&host, pairing_code, cx)
        .await
        .expect("a fresh code should pair");
    let reused = pair(&host, pairing_code, cx).await;
    assert!(matches!(reused, Err(PairingError::InvalidCode)));
    assert_eq!(
        host.read_with(cx, |host, _| host.paired_devices().count()),
        1
    );
}

#[gpui::test]
async fn test_expired_pairing_code_is_rejected(cx: &mut TestAppContext) {
    let (host, _tailscale, _db) = new_host("test_expired_pairing_code_is_rejected", cx).await;
    let (session, payload) = start_pairing(&host, cx);
    let pairing_code = payload["pairing_code"].as_str().unwrap_or_default();

    cx.executor()
        .advance_clock(PAIRING_CODE_LIFETIME + Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(
        session.read_with(cx, |session, _| session.state().clone()),
        PairingState::Expired
    );

    let expired = pair(&host, pairing_code, cx).await;
    assert!(matches!(expired, Err(PairingError::InvalidCode)));
    assert!(!host.read_with(cx, |host, _| host.has_paired_devices()));
}

#[gpui::test]
async fn test_pairing_code_is_rejected_after_the_dialog_closes(cx: &mut TestAppContext) {
    let (host, _tailscale, _db) =
        new_host("test_pairing_code_is_rejected_after_the_dialog_closes", cx).await;
    let (session, payload) = start_pairing(&host, cx);
    let pairing_code = payload["pairing_code"].as_str().unwrap_or_default();

    drop(session);
    cx.run_until_parked();

    let after_close = pair(&host, pairing_code, cx).await;
    assert!(matches!(after_close, Err(PairingError::InvalidCode)));
    assert!(!host.read_with(cx, |host, _| host.has_paired_devices()));
}

#[gpui::test]
async fn test_connection_without_a_valid_token_is_rejected(cx: &mut TestAppContext) {
    let (host, _tailscale, _db) =
        new_host("test_connection_without_a_valid_token_is_rejected", cx).await;
    let (_session, payload) = start_pairing(&host, cx);
    let pairing_code = payload["pairing_code"].as_str().unwrap_or_default();
    pair(&host, pairing_code, cx)
        .await
        .expect("a fresh code should pair");

    assert_eq!(
        TestDevice::connect(&host, None, cx).await.err(),
        Some(ConnectionRejected::MissingToken)
    );
    assert_eq!(
        TestDevice::connect(&host, Some("Bearer not-a-device-token"), cx)
            .await
            .err(),
        Some(ConnectionRejected::InvalidToken)
    );
}

#[gpui::test]
async fn test_revoke_closes_open_connections_and_rejects_later_ones(cx: &mut TestAppContext) {
    let (host, tailscale, _db) = new_host(
        "test_revoke_closes_open_connections_and_rejects_later_ones",
        cx,
    )
    .await;
    tailscale.add_device(phone_address(), "nPhone1CNTRL", &[PAIRED_DEVICE_TAG]);
    let (_session, payload) = start_pairing(&host, cx);
    let pairing_code = payload["pairing_code"].as_str().unwrap_or_default();
    let response = pair_from(&host, pairing_code, phone_address(), cx)
        .await
        .expect("a fresh code should pair");
    let authorization = bearer(&response);
    let device = TestDevice::connect(&host, Some(&authorization), cx)
        .await
        .expect("a paired device should connect");
    device
        .initialize()
        .await
        .expect("the Host should answer the handshake");

    let device_id = host.read_with(cx, |host, _| {
        host.paired_devices()
            .next()
            .map(|device| device.id)
            .expect("the device should be in the registry")
    });
    host.update(cx, |host, cx| host.revoke(device_id, cx))
        .await
        .expect("revoking should succeed");
    cx.run_until_parked();

    assert!(device.is_closed(), "revoking should close the connection");
    assert!(device.initialize().await.is_err());
    assert_eq!(
        TestDevice::connect(&host, Some(&authorization), cx)
            .await
            .err(),
        Some(ConnectionRejected::InvalidToken)
    );
    assert!(!host.read_with(cx, |host, _| host.has_paired_devices()));
}

#[gpui::test]
async fn test_a_new_connection_replaces_the_devices_previous_one(cx: &mut TestAppContext) {
    let (host, _tailscale, _db) = new_host(
        "test_a_new_connection_replaces_the_devices_previous_one",
        cx,
    )
    .await;
    let (_session, payload) = start_pairing(&host, cx);
    let pairing_code = payload["pairing_code"].as_str().unwrap_or_default();
    let response = pair(&host, pairing_code, cx)
        .await
        .expect("a fresh code should pair");

    let first = TestDevice::connect(&host, Some(&bearer(&response)), cx)
        .await
        .expect("a paired device should connect");
    let second = TestDevice::connect(&host, Some(&bearer(&response)), cx)
        .await
        .expect("a paired device should connect again");
    cx.run_until_parked();

    assert!(first.is_closed());
    second
        .initialize()
        .await
        .expect("the new connection should work");
}

#[gpui::test]
async fn test_registry_keeps_only_a_hash_of_the_token(cx: &mut TestAppContext) {
    let (host, tailscale, db) = new_host("test_registry_keeps_only_a_hash_of_the_token", cx).await;
    let (_session, payload) = start_pairing(&host, cx);
    let pairing_code = payload["pairing_code"].as_str().unwrap_or_default();
    let response = pair(&host, pairing_code, cx)
        .await
        .expect("a fresh code should pair");

    let stored = db.list_devices().expect("the registry should be readable");
    assert_eq!(stored.len(), 1);
    let stored_record = format!("{:?}", stored[0]);
    assert!(!stored_record.contains(&response.device_token));
    assert_ne!(
        stored[0].token_hash.as_bytes().as_slice(),
        response.device_token.as_bytes()
    );

    // A Host started later from the same registry still knows the device.
    drop(host);
    let restarted = cx.new(|cx| Host::new_without_listener(tailscale.clone(), db.clone(), cx));
    let device = TestDevice::connect(&restarted, Some(&bearer(&response)), cx)
        .await
        .expect("the device should still connect after a restart");
    device
        .initialize()
        .await
        .expect("the Host should answer the handshake");
}

#[gpui::test]
async fn test_pairing_waits_for_tailscale(cx: &mut TestAppContext) {
    let (host, tailscale, _db) = new_host("test_pairing_waits_for_tailscale", cx).await;
    tailscale.set_status(TailscaleStatus::NeedsLogin);
    let session = host
        .update(cx, |host, cx| host.start_pairing(cx))
        .expect("Pairing should start");
    cx.run_until_parked();

    let blocker = host.read_with(cx, |host, cx| host.pairing_payload(&session, cx).err());
    assert!(
        blocker
            .as_ref()
            .is_some_and(|blocker| blocker.contains("isn't signed in")),
        "unexpected explanation: {blocker:?}"
    );

    tailscale.set_status(TailscaleStatus::Running(identity()));
    host.update(cx, |host, cx| host.refresh_tailscale_status(cx));
    cx.run_until_parked();
    assert!(host.read_with(cx, |host, cx| host.pairing_payload(&session, cx).is_ok()));
}

fn pair_from(
    host: &Entity<Host>,
    pairing_code: &str,
    address: IpAddr,
    cx: &mut TestAppContext,
) -> Task<Result<PairingResponse, PairingError>> {
    host.update(cx, |host, cx| {
        host.pair_from(
            PairingRequest {
                pairing_code: pairing_code.to_string(),
                device_name: "Pixel".into(),
                push_token: None,
            },
            Some(address),
            cx,
        )
    })
}

/// Releases the dialog's session the way closing the dialog does. Release
/// observers run only when effects are flushed, which an update does.
fn close_dialog(session: Entity<PairingSession>, cx: &mut TestAppContext) {
    drop(session);
    cx.update(|_| {});
    cx.run_until_parked();
}

fn phone_address() -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(100, 90, 1, 2))
}

#[gpui::test]
async fn test_auth_key_is_deleted_when_the_dialog_closes_unused(cx: &mut TestAppContext) {
    let (host, tailscale, _db) =
        new_host("test_auth_key_is_deleted_when_the_dialog_closes_unused", cx).await;
    let (session, payload) = start_pairing(&host, cx);
    assert_eq!(
        tailscale.auth_keys(),
        [AuthKey {
            id: "k1CNTRL".into(),
            key: payload["tailscale_auth_key"]
                .as_str()
                .expect("the payload should have an auth key")
                .into(),
        }]
    );

    close_dialog(session, cx);

    assert_eq!(tailscale.auth_keys(), []);
}

#[gpui::test]
async fn test_auth_key_is_deleted_when_the_dialog_closes_after_pairing(cx: &mut TestAppContext) {
    let (host, tailscale, _db) = new_host(
        "test_auth_key_is_deleted_when_the_dialog_closes_after_pairing",
        cx,
    )
    .await;
    let (session, payload) = start_pairing(&host, cx);
    let pairing_code = payload["pairing_code"].as_str().unwrap_or_default();
    pair(&host, pairing_code, cx)
        .await
        .expect("a fresh code should pair");

    close_dialog(session, cx);

    assert_eq!(tailscale.auth_keys(), []);
    assert_eq!(tailscale.created_auth_key_count(), 1);
}

#[gpui::test]
async fn test_auth_key_that_arrives_after_the_dialog_closed_is_deleted(cx: &mut TestAppContext) {
    let (host, tailscale, _db) = new_host(
        "test_auth_key_that_arrives_after_the_dialog_closed_is_deleted",
        cx,
    )
    .await;
    let session = host
        .update(cx, |host, cx| host.start_pairing(cx))
        .expect("Pairing should start");

    // Closed before the key request finished.
    close_dialog(session, cx);

    assert_eq!(tailscale.created_auth_key_count(), 1);
    assert_eq!(tailscale.auth_keys(), []);
}

#[gpui::test]
async fn test_a_new_code_comes_with_a_new_auth_key(cx: &mut TestAppContext) {
    let (host, tailscale, _db) = new_host("test_a_new_code_comes_with_a_new_auth_key", cx).await;
    let (session, _payload) = start_pairing(&host, cx);
    cx.executor()
        .advance_clock(PAIRING_CODE_LIFETIME + Duration::from_secs(1));
    cx.run_until_parked();

    host.update(cx, |host, cx| host.renew_pairing(&session, cx))
        .expect("a new code should be created");
    cx.run_until_parked();

    let payload = host
        .read_with(cx, |host, cx| host.pairing_payload(&session, cx))
        .expect("the new QR code should be ready");
    assert_eq!(
        tailscale.auth_keys(),
        [AuthKey {
            id: "k2CNTRL".into(),
            key: payload.tailscale_auth_key,
        }],
        "the first key should be deleted"
    );
}

#[gpui::test]
async fn test_pairing_explains_the_missing_setup_until_it_is_done(cx: &mut TestAppContext) {
    let (host, tailscale, _db, _credentials) = new_host_with_client(
        "test_pairing_explains_the_missing_setup_until_it_is_done",
        None,
        cx,
    )
    .await;
    let session = host
        .update(cx, |host, cx| host.start_pairing(cx))
        .expect("Pairing should start");
    cx.run_until_parked();

    assert_eq!(
        host.read_with(cx, |host, _| host.tailscale_setup()),
        TailscaleSetup::NotSetUp
    );
    let blocker = host.read_with(cx, |host, cx| host.pairing_payload(&session, cx).err());
    assert!(
        blocker
            .as_ref()
            .is_some_and(|blocker| blocker.contains("Finish the Tailscale setup")),
        "unexpected explanation: {blocker:?}"
    );
    assert_eq!(
        host.read_with(cx, |host, _| host.pairing_blocker()),
        blocker,
        "the settings page should explain it too"
    );
    assert_eq!(tailscale.created_auth_key_count(), 0);

    let client = oauth_client();
    host.update(cx, |host, cx| {
        host.set_up_tailscale(&client.client_id, &client.client_secret, cx)
    })
    .await
    .expect("the client should be accepted");
    cx.run_until_parked();

    let payload = host
        .read_with(cx, |host, cx| host.pairing_payload(&session, cx))
        .expect("the open dialog should get its key once the setup is done");
    assert_eq!(
        tailscale.auth_keys(),
        [AuthKey {
            id: "k2CNTRL".into(),
            key: payload.tailscale_auth_key,
        }],
        "the check's own key should be deleted"
    );
}

#[gpui::test]
async fn test_oauth_client_is_checked_and_kept_only_in_the_credential_store(
    cx: &mut TestAppContext,
) {
    let (host, tailscale, _db, credentials) = new_host_with_client(
        "test_oauth_client_is_checked_and_kept_only_in_the_credential_store",
        None,
        cx,
    )
    .await;
    host.update(cx, |host, cx| host.load_tailscale_setup(cx));
    cx.run_until_parked();

    let refused = host
        .update(cx, |host, cx| {
            host.set_up_tailscale("client-id", "tskey-client-wrong", cx)
        })
        .await;
    assert!(refused.is_err());
    let error = host.read_with(cx, |host, _| host.oauth_client_error().cloned());
    assert!(
        error
            .as_ref()
            .is_some_and(|error| error.contains("Check its ID and secret")),
        "unexpected error: {error:?}"
    );
    assert_eq!(
        host.read_with(cx, |host, _| host.tailscale_setup()),
        TailscaleSetup::NotSetUp
    );
    assert!(credentials.state.lock().keys.is_empty());

    host.update(cx, |host, cx| {
        host.set_up_tailscale(" client-id ", "tskey-client-secret\n", cx)
    })
    .await
    .expect("the right client should be accepted");
    assert_eq!(
        host.read_with(cx, |host, _| host.tailscale_setup()),
        TailscaleSetup::SetUp {
            client_id: "client-id".into()
        }
    );
    assert_eq!(
        host.read_with(cx, |host, _| host.oauth_client_error().cloned()),
        None
    );
    assert_eq!(tailscale.created_auth_key_count(), 1);
    assert_eq!(
        tailscale.auth_keys(),
        [],
        "the check's key should be deleted"
    );
    let stored = credentials
        .state
        .lock()
        .keys
        .values()
        .map(|secret| String::from_utf8_lossy(secret).into_owned())
        .collect::<Vec<_>>();
    assert!(
        matches!(stored.as_slice(), [stored] if stored.contains("tskey-client-secret")),
        "the client should be in the credential store: {stored:?}"
    );
    let settings = cx.update(|cx| {
        serde_json::to_string(&cx.global::<SettingsStore>().raw_user_settings())
            .expect("the settings should serialize")
    });
    assert!(!settings.contains("tskey-client-secret"));

    // A Host started later reads it back.
    let restarted_db = PairedDevicesDb::open_test_db(
        "test_oauth_client_is_checked_and_kept_only_in_the_credential_store_2",
    )
    .await;
    let restarted = cx.new(|cx| Host::new_without_listener(tailscale.clone(), restarted_db, cx));
    restarted.update(cx, |host, cx| host.load_tailscale_setup(cx));
    cx.run_until_parked();
    assert_eq!(
        restarted.read_with(cx, |host, _| host.tailscale_setup()),
        TailscaleSetup::SetUp {
            client_id: "client-id".into()
        }
    );

    host.update(cx, |host, cx| host.remove_tailscale_setup(cx))
        .await
        .expect("the client should be removed");
    assert_eq!(
        host.read_with(cx, |host, _| host.tailscale_setup()),
        TailscaleSetup::NotSetUp
    );
    assert!(credentials.state.lock().keys.is_empty());
}

#[gpui::test]
async fn test_revoke_removes_the_phone_from_the_tailnet(cx: &mut TestAppContext) {
    let (host, tailscale, db) =
        new_host("test_revoke_removes_the_phone_from_the_tailnet", cx).await;
    tailscale.add_device(phone_address(), "nPhone1CNTRL", &[PAIRED_DEVICE_TAG]);
    tailscale.add_device(
        IpAddr::V4(Ipv4Addr::new(100, 90, 9, 9)),
        "nLaptopCNTRL",
        &[],
    );
    let (_session, payload) = start_pairing(&host, cx);
    let pairing_code = payload["pairing_code"].as_str().unwrap_or_default();

    pair_from(&host, pairing_code, phone_address(), cx)
        .await
        .expect("a fresh code should pair");

    let device = host.read_with(cx, |host, _| {
        host.paired_devices()
            .next()
            .cloned()
            .expect("the device should be paired")
    });
    assert_eq!(device.tailscale_device_id.as_deref(), Some("nPhone1CNTRL"));
    let stored = db.list_devices().expect("the registry should be readable");
    assert_eq!(
        stored
            .iter()
            .map(|stored| stored.device.tailscale_device_id.as_deref())
            .collect::<Vec<_>>(),
        [Some("nPhone1CNTRL")]
    );

    host.update(cx, |host, cx| host.revoke(device.id, cx))
        .await
        .expect("revoking should succeed");

    assert_eq!(tailscale.devices(), ["nLaptopCNTRL"]);
}

#[gpui::test]
async fn test_revoke_reports_a_phone_it_could_not_remove_from_the_tailnet(cx: &mut TestAppContext) {
    let (host, tailscale, _db) = new_host(
        "test_revoke_reports_a_phone_it_could_not_remove_from_the_tailnet",
        cx,
    )
    .await;
    tailscale.add_device(phone_address(), "nPhone1CNTRL", &[PAIRED_DEVICE_TAG]);
    let (_session, payload) = start_pairing(&host, cx);
    let pairing_code = payload["pairing_code"].as_str().unwrap_or_default();
    pair_from(&host, pairing_code, phone_address(), cx)
        .await
        .expect("a fresh code should pair");
    let device_id = host.read_with(cx, |host, _| {
        host.paired_devices()
            .next()
            .map(|device| device.id)
            .expect("the device should be paired")
    });

    // The OAuth client was deleted in Tailscale's admin console.
    tailscale.set_oauth_client(OAuthClient {
        client_id: "another-client".into(),
        client_secret: "tskey-client-another".into(),
    });
    let revoked = host.update(cx, |host, cx| host.revoke(device_id, cx)).await;

    let error = format!(
        "{:#}",
        revoked.expect_err("removing the device should fail")
    );
    assert!(
        error.contains("couldn't remove it from your tailnet"),
        "unexpected error: {error}"
    );
    assert!(!host.read_with(cx, |host, _| host.has_paired_devices()));
    assert_eq!(tailscale.devices(), ["nPhone1CNTRL"]);
}

#[gpui::test]
async fn test_pairing_from_an_unknown_address_still_pairs(cx: &mut TestAppContext) {
    let (host, _tailscale, _db) =
        new_host("test_pairing_from_an_unknown_address_still_pairs", cx).await;
    let (_session, payload) = start_pairing(&host, cx);
    let pairing_code = payload["pairing_code"].as_str().unwrap_or_default();

    let response = pair_from(&host, pairing_code, phone_address(), cx).await;

    assert!(response.is_ok());
    assert_eq!(
        host.read_with(cx, |host, _| host
            .paired_devices()
            .next()
            .map(|device| device.tailscale_device_id.clone())),
        Some(None)
    );
}

#[gpui::test]
async fn test_pairing_from_an_untagged_tailnet_device_records_no_device(cx: &mut TestAppContext) {
    let (host, tailscale, _db) = new_host(
        "test_pairing_from_an_untagged_tailnet_device_records_no_device",
        cx,
    )
    .await;
    // The address belongs to one of the user's own machines, not a phone that joined with
    // Pairing's auth key, so Revoke must never remove it.
    tailscale.add_device(phone_address(), "nLaptopCNTRL", &[]);
    let (_session, payload) = start_pairing(&host, cx);
    let pairing_code = payload["pairing_code"].as_str().unwrap_or_default();

    pair_from(&host, pairing_code, phone_address(), cx)
        .await
        .expect("a fresh code should pair");
    let device = host.read_with(cx, |host, _| {
        host.paired_devices()
            .next()
            .cloned()
            .expect("the device should be paired")
    });
    assert_eq!(device.tailscale_device_id, None);

    let revoked = host.update(cx, |host, cx| host.revoke(device.id, cx)).await;
    assert_eq!(tailscale.devices(), ["nLaptopCNTRL"]);
    let error = format!(
        "{:#}",
        revoked.expect_err("Revoke should say the phone is still on the tailnet")
    );
    assert!(
        error.contains("Remove it in Tailscale's admin console"),
        "unexpected error: {error}"
    );
    assert!(!host.read_with(cx, |host, _| host.has_paired_devices()));
}

#[gpui::test]
async fn test_revoke_that_cannot_update_the_registry_keeps_the_device(cx: &mut TestAppContext) {
    let (host, tailscale, db) = new_host(
        "test_revoke_that_cannot_update_the_registry_keeps_the_device",
        cx,
    )
    .await;
    tailscale.add_device(phone_address(), "nPhone1CNTRL", &[PAIRED_DEVICE_TAG]);
    let (_session, payload) = start_pairing(&host, cx);
    let pairing_code = payload["pairing_code"].as_str().unwrap_or_default();
    let response = pair_from(&host, pairing_code, phone_address(), cx)
        .await
        .expect("a fresh code should pair");
    let device_id = host.read_with(cx, |host, _| {
        host.paired_devices()
            .next()
            .map(|device| device.id)
            .expect("the device should be paired")
    });
    db.write(|connection| connection.exec("DROP TABLE paired_devices")?())
        .await
        .expect("the registry table should be dropped");

    let revoked = host.update(cx, |host, cx| host.revoke(device_id, cx)).await;

    assert!(revoked.is_err(), "Revoke should report the failure");
    assert!(
        host.read_with(cx, |host, _| host.has_paired_devices()),
        "a device whose record is still saved must stay listed, since its token works again after a restart"
    );
    TestDevice::connect(&host, Some(&bearer(&response)), cx)
        .await
        .expect("the device should still be able to connect");
    assert_eq!(
        tailscale.devices(),
        ["nPhone1CNTRL"],
        "the phone should stay on the tailnet while it's paired"
    );
}

/// The real listener, on a loopback address that stands in for the tailnet
/// address: a phone pairs over HTTP and then speaks ACP over a WebSocket.
#[gpui::test]
async fn test_listener_pairs_and_connects_over_a_real_socket(cx: &mut TestAppContext) {
    use async_tungstenite::tungstenite::{Message, client::IntoClientRequest as _};
    use futures::{AsyncReadExt as _, AsyncWriteExt as _, StreamExt as _};
    use gpui::UpdateGlobal as _;

    cx.executor().allow_parking();
    cx.update(|cx| {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.paired_devices.get_or_insert_default().port = Some(0);
            })
        });
    });
    let (tailscale, _credentials) = tailnet(Some(oauth_client()), cx).await;
    tailscale.set_status(TailscaleStatus::Running(TailnetIdentity {
        host_name: "loopback".into(),
        ipv4: Ipv4Addr::LOCALHOST,
        magic_dns_name: None,
    }));
    tailscale.add_device(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        "nPhone1CNTRL",
        &[PAIRED_DEVICE_TAG],
    );
    let db =
        PairedDevicesDb::open_test_db("test_listener_pairs_and_connects_over_a_real_socket").await;
    let host = cx.new(|cx| Host::new(tailscale, db, cx));
    let session = host
        .update(cx, |host, cx| host.start_pairing(cx))
        .expect("Pairing should start");
    cx.run_until_parked();
    let address = match host.read_with(cx, |host, _| host.listener_state().clone()) {
        crate::ListenerState::Listening(address) => address,
        state => panic!("the Host should be listening, but it's {state:?}"),
    };
    assert_eq!(address.ip(), Ipv4Addr::LOCALHOST);
    let payload = host
        .read_with(cx, |host, cx| host.pairing_payload(&session, cx))
        .expect("the QR code should be ready");
    assert_eq!(payload.port, address.port());

    let body = serde_json::json!({
        "pairing_code": payload.pairing_code,
        "device_name": "Pixel",
    })
    .to_string();
    let mut stream = smol::net::TcpStream::connect(address)
        .await
        .expect("the listener should accept connections");
    stream
        .write_all(
            format!(
                "POST {} HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                crate::PAIR_PATH,
                body.len()
            )
            .as_bytes(),
        )
        .await
        .expect("the request should be sent");
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .await
        .expect("the response should arrive");
    let (status_line, response_body) = response
        .split_once("\r\n\r\n")
        .map(|(head, body)| (head.lines().next().unwrap_or_default(), body))
        .expect("the response should have a head and a body");
    assert_eq!(status_line, "HTTP/1.1 200 OK");
    let pairing: PairingResponse =
        serde_json::from_str(response_body).expect("the body should be a Pairing response");
    assert_eq!(
        host.read_with(cx, |host, _| host
            .paired_devices()
            .next()
            .and_then(|device| device.tailscale_device_id.clone())),
        Some("nPhone1CNTRL".to_string()),
        "the Host should look up the phone's Tailscale device from the request's address"
    );

    let websocket_request = || {
        format!("ws://{address}{}", crate::CONNECT_PATH)
            .into_client_request()
            .expect("the URL should be valid")
    };
    let stream = smol::net::TcpStream::connect(address)
        .await
        .expect("the listener should accept connections");
    let rejected = async_tungstenite::client_async(websocket_request(), stream).await;
    assert!(
        rejected.is_err(),
        "a connection without a token should be rejected"
    );

    let mut request = websocket_request();
    request.headers_mut().insert(
        "Authorization",
        bearer(&pairing)
            .parse()
            .expect("the header should be valid"),
    );
    let stream = smol::net::TcpStream::connect(address)
        .await
        .expect("the listener should accept connections");
    let (mut websocket, _) = async_tungstenite::client_async(request, stream)
        .await
        .expect("a paired device should get a WebSocket");
    websocket
        .send(Message::text(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}"#,
        ))
        .await
        .expect("the request should be sent");
    let reply = loop {
        match websocket.next().await {
            Some(Ok(Message::Text(text))) => break text,
            Some(Ok(_)) => continue,
            other => panic!("expected an initialize response, got {other:?}"),
        }
    };
    let reply: serde_json::Value =
        serde_json::from_str(reply.as_str()).expect("the reply should be JSON");
    assert_eq!(reply["id"], 1);
    assert_eq!(reply["result"]["protocolVersion"], 1);
    assert_eq!(reply["result"]["agentInfo"]["title"], "loopback");
}

// Watching Threads.

/// An agent whose saved sessions replay a scripted history when loaded.
#[derive(Clone)]
struct HistoryAgent {
    stub: StubAgentConnection,
    histories: Arc<parking_lot::Mutex<HashMap<String, Vec<acp::SessionUpdate>>>>,
}

impl HistoryAgent {
    fn new() -> Self {
        Self {
            stub: StubAgentConnection::new().with_supports_load_session(true),
            histories: Arc::default(),
        }
    }

    fn save_history(&self, session_id: &str, history: Vec<acp::SessionUpdate>) {
        self.histories
            .lock()
            .insert(session_id.to_string(), history);
    }
}

impl AgentConnection for HistoryAgent {
    fn agent_id(&self) -> AgentId {
        self.stub.agent_id()
    }

    fn telemetry_id(&self) -> SharedString {
        "history".into()
    }

    fn shutdown(&self) {
        self.stub.shutdown();
    }

    fn new_session(
        self: Rc<Self>,
        project: Entity<Project>,
        work_dirs: PathList,
        cx: &mut App,
    ) -> Task<anyhow::Result<Entity<AcpThread>>> {
        Rc::new(self.stub.clone()).new_session(project, work_dirs, cx)
    }

    fn supports_load_session(&self) -> bool {
        true
    }

    fn load_session(
        self: Rc<Self>,
        session_id: acp_v2::SessionId,
        project: Entity<Project>,
        work_dirs: PathList,
        title: Option<SharedString>,
        cx: &mut App,
    ) -> Task<anyhow::Result<Entity<AcpThread>>> {
        let history = self
            .histories
            .lock()
            .get(session_id.0.as_ref())
            .cloned()
            .unwrap_or_default();
        let load =
            Rc::new(self.stub.clone()).load_session(session_id, project, work_dirs, title, cx);
        cx.spawn(async move |cx| {
            let thread = load.await?;
            thread.update(cx, |thread, cx| {
                for update in history {
                    thread.handle_session_update(update, cx)?;
                }
                anyhow::Ok(())
            })?;
            Ok(thread)
        })
    }

    fn auth_methods(&self) -> &[acp_v2::AuthMethod] {
        &[]
    }

    fn authenticate(
        &self,
        _method: acp_v2::AuthMethodId,
        _cx: &mut App,
    ) -> Task<anyhow::Result<()>> {
        Task::ready(Ok(()))
    }

    fn prompt(
        &self,
        params: acp_v2::PromptRequest,
        cx: &mut App,
    ) -> Task<anyhow::Result<acp::PromptResponse>> {
        self.stub.prompt(params, cx)
    }

    fn cancel(&self, session_id: &acp_v2::SessionId, cx: &mut App) -> anyhow::Result<()> {
        self.stub.cancel(session_id, cx)
    }

    fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
        self
    }
}

struct ThreadsHost {
    host: Entity<Host>,
    app_state: Arc<AppState>,
    agent: HistoryAgent,
}

impl ThreadsHost {
    async fn new(db_name: &'static str, cx: &mut TestAppContext) -> Self {
        agent_ui::test_support::init_test(cx);
        let app_state = cx.update(|cx| {
            ThreadMetadataStore::init_global(cx);
            let app_state = AppState::test(cx);
            AppState::set_global(app_state.clone(), cx);
            app_state
        });
        let fs = app_state.fs.as_fake();
        fs.insert_tree(path!("/project"), json!({ "file.txt": "Hello\n" }))
            .await;
        fs.insert_tree(path!("/other"), json!({ "notes.md": "" }))
            .await;

        let db = PairedDevicesDb::open_test_db(db_name).await;
        let (tailscale, _credentials) = tailnet(Some(oauth_client()), cx).await;
        let host = cx.new(|cx| Host::new_without_listener(tailscale, db, cx));
        let agent = HistoryAgent::new();
        host.update(cx, |host, cx| {
            let agent = agent.clone();
            host.threads().update(cx, |threads, _| {
                threads.set_agent_servers(Rc::new(move |_, _| {
                    Ok(Rc::new(StubAgentServer::new(agent.clone())) as Rc<dyn AgentServer>)
                }));
            });
        });
        Self {
            host,
            app_state,
            agent,
        }
    }

    async fn connect_device(&self, cx: &mut TestAppContext) -> TestDevice {
        let (_session, payload) = start_pairing(&self.host, cx);
        let pairing_code = payload["pairing_code"].as_str().unwrap_or_default();
        let response = pair(&self.host, pairing_code, cx)
            .await
            .expect("a fresh code should pair");
        let device = TestDevice::connect(&self.host, Some(&bearer(&response)), cx)
            .await
            .expect("a paired device should connect");
        device
            .initialize()
            .await
            .expect("the Host should answer the handshake");
        device
    }

    /// Records a Thread in the threads sidebar's store.
    fn save_thread(
        &self,
        session_id: Option<&str>,
        folders: &[&str],
        remote_connection: Option<RemoteConnectionOptions>,
        archived: bool,
        cx: &mut TestAppContext,
    ) -> ThreadId {
        let thread_id = ThreadId::new();
        let folder_paths = PathList::new(folders);
        let worktree_paths = WorktreePaths::from_path_lists(folder_paths.clone(), folder_paths)
            .expect("same lengths");
        cx.update(|cx| {
            ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                store.save(
                    ThreadMetadata {
                        thread_id,
                        session_id: session_id.map(acp_v2::SessionId::new),
                        agent_id: self.agent.agent_id(),
                        title: Some(format!("Thread in {}", folders.join(", ")).into()),
                        title_override: None,
                        updated_at: Utc::now(),
                        created_at: None,
                        interacted_at: None,
                        worktree_paths,
                        remote_connection,
                        archived,
                    },
                    cx,
                )
            })
        });
        cx.run_until_parked();
        thread_id
    }

    fn held_thread(
        &self,
        thread_id: ThreadId,
        cx: &mut TestAppContext,
    ) -> Option<Entity<AcpThread>> {
        cx.update(|cx| {
            HostThreads::global(cx)
                .read(cx)
                .held_thread(thread_id)
                .cloned()
        })
    }
}

fn session_id_of(thread_id: ThreadId) -> acp::SessionId {
    acp::SessionId::new(thread_id.to_key_string())
}

fn load_request(thread_id: ThreadId) -> acp::LoadSessionRequest {
    acp::LoadSessionRequest::new(session_id_of(thread_id), path!("/project"))
}

fn agent_text(text: &str) -> acp::SessionUpdate {
    acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(text.into()))
}

fn user_text(text: &str) -> acp::SessionUpdate {
    acp::SessionUpdate::UserMessageChunk(acp::ContentChunk::new(text.into()))
}

fn edit_tool_call() -> acp::ToolCall {
    acp::ToolCall::new("edit-1", "Edit file.txt")
        .kind(acp::ToolKind::Edit)
        .status(acp::ToolCallStatus::InProgress)
        .content(vec![acp::ToolCallContent::Diff(
            acp::Diff::new(path!("/project/file.txt"), "Hi\n").old_text("Hello\n".to_string()),
        )])
}

/// Starts a turn that runs until the test ends it.
fn start_turn(thread: &Entity<AcpThread>, cx: &mut TestAppContext) -> Task<()> {
    let turn = thread.update(cx, |thread, cx| thread.send_raw("Go on", cx));
    let task = cx.background_spawn(async move {
        turn.await.ok();
    });
    cx.run_until_parked();
    task
}

fn end_turn(agent: &HistoryAgent, thread: &Entity<AcpThread>, cx: &mut TestAppContext) {
    let session_id = thread.read_with(cx, |thread, _| thread.session_id().clone());
    agent.stub.end_turn(session_id, acp::StopReason::EndTurn);
    cx.run_until_parked();
}

#[gpui::test]
async fn test_device_lists_threads_with_their_project_and_status(cx: &mut TestAppContext) {
    let threads_host = ThreadsHost::new(
        "test_device_lists_threads_with_their_project_and_status",
        cx,
    )
    .await;
    let device = threads_host.connect_device(cx).await;

    let saved = threads_host.save_thread(Some("saved"), &[path!("/project")], None, false, cx);
    threads_host.save_thread(Some("archived"), &[path!("/project")], None, true, cx);
    threads_host.save_thread(None, &[path!("/project")], None, false, cx);
    let remote = threads_host.save_thread(
        Some("remote"),
        &["/home/me/app"],
        Some(RemoteConnectionOptions::Ssh(SshConnectionOptions {
            host: "build-box".into(),
            ..Default::default()
        })),
        false,
        cx,
    );
    // A running Thread whose Project is open, here without a window.
    let project = Project::test(
        threads_host.app_state.fs.clone(),
        [path!("/other").as_ref()],
        cx,
    )
    .await;
    let thread = cx
        .update(|cx| {
            Rc::new(threads_host.agent.stub.clone()).new_session(
                project.clone(),
                PathList::new(&[path!("/other")]),
                cx,
            )
        })
        .await
        .expect("the stub agent should start a session");
    let session_id = thread.read_with(cx, |thread, _| thread.session_id().0.to_string());
    let running = threads_host.save_thread(Some(&session_id), &[path!("/other")], None, false, cx);
    let _turn = start_turn(&thread, cx);

    let response = device
        .request(acp::ListSessionsRequest::new())
        .await
        .expect("the Host should list sessions");

    let sessions = response
        .sessions
        .iter()
        .map(|session| {
            let zed = session
                .meta
                .as_ref()
                .and_then(|meta| meta.get("zed"))
                .cloned()
                .unwrap_or_default();
            (session.session_id.clone(), (session.cwd.clone(), zed))
        })
        .collect::<HashMap<_, _>>();
    assert_eq!(
        sessions.len(),
        3,
        "archived Threads and drafts should be left out: {sessions:#?}"
    );
    assert_eq!(
        sessions[&session_id_of(saved)],
        (
            PathBuf::from(path!("/project")),
            json!({
                "agent": "stub",
                "status": "idle",
                "project": {
                    "id": local_project_id(&[path!("/project")]),
                    "paths": [path!("/project")],
                    "remote": null,
                },
            })
        )
    );
    assert_eq!(
        sessions[&session_id_of(running)],
        (
            PathBuf::from(path!("/other")),
            json!({
                "agent": "stub",
                "status": "running",
                "project": {
                    "id": local_project_id(&[path!("/other")]),
                    "paths": [path!("/other")],
                    "remote": null,
                },
            })
        )
    );
    assert_eq!(
        sessions[&session_id_of(remote)],
        (
            PathBuf::from("/home/me/app"),
            json!({
                "agent": "stub",
                "status": "idle",
                "project": {
                    "id": ProjectLocation {
                        paths: PathList::new(&["/home/me/app"]),
                        remote: Some(build_box()),
                    }
                    .id(),
                    "paths": ["/home/me/app"],
                    "remote": { "kind": "ssh", "name": "build-box" },
                },
            })
        )
    );
}

#[gpui::test]
async fn test_status_changes_reach_connected_devices(cx: &mut TestAppContext) {
    let threads_host = ThreadsHost::new("test_status_changes_reach_connected_devices", cx).await;
    let device = threads_host.connect_device(cx).await;
    let project = Project::test(
        threads_host.app_state.fs.clone(),
        [path!("/other").as_ref()],
        cx,
    )
    .await;
    let thread = cx
        .update(|cx| {
            Rc::new(threads_host.agent.stub.clone()).new_session(
                project.clone(),
                PathList::new(&[path!("/other")]),
                cx,
            )
        })
        .await
        .expect("the stub agent should start a session");
    let session_id = thread.read_with(cx, |thread, _| thread.session_id().0.to_string());
    let thread_id =
        threads_host.save_thread(Some(&session_id), &[path!("/other")], None, false, cx);
    device.take_notifications();

    let _turn = start_turn(&thread, cx);
    end_turn(&threads_host.agent, &thread, cx);

    assert_eq!(
        device.take_notifications(),
        [
            DeviceNotification::ThreadStatus(ThreadStatusNotification {
                session_id: session_id_of(thread_id),
                status: ThreadStatus::Running,
            }),
            DeviceNotification::ThreadStatus(ThreadStatusNotification {
                session_id: session_id_of(thread_id),
                status: ThreadStatus::Idle,
            }),
        ]
    );
}

#[gpui::test]
async fn test_loading_a_saved_thread_replays_it_without_opening_a_window(cx: &mut TestAppContext) {
    let threads_host = ThreadsHost::new(
        "test_loading_a_saved_thread_replays_it_without_opening_a_window",
        cx,
    )
    .await;
    let device = threads_host.connect_device(cx).await;
    let thread_id = threads_host.save_thread(Some("saved"), &[path!("/project")], None, false, cx);
    threads_host.agent.save_history(
        "saved",
        vec![
            user_text("Fix the greeting"),
            agent_text("Editing it now."),
            acp::SessionUpdate::ToolCall(edit_tool_call()),
        ],
    );

    device
        .request(load_request(thread_id))
        .await
        .expect("the Host should load the saved Thread");

    assert_eq!(
        device.take_session_updates(&session_id_of(thread_id)),
        [
            user_text("Fix the greeting"),
            agent_text("Editing it now."),
            acp::SessionUpdate::ToolCall(edit_tool_call()),
            acp::SessionUpdate::SessionInfoUpdate(
                acp::SessionInfoUpdate::new().title(format!("Thread in {}", path!("/project")))
            ),
        ],
        "the history should arrive before the load response"
    );
    assert!(
        cx.windows().is_empty(),
        "loading a Thread shouldn't open a window"
    );
    let thread = threads_host
        .held_thread(thread_id, cx)
        .expect("the Host should hold the Thread the device opened");
    let project = thread.read_with(cx, |thread, _| thread.project().clone());
    cx.update(|cx| {
        assert_eq!(
            HostThreads::global(cx)
                .read(cx)
                .held_local_project(&PathList::new(&[path!("/project")]), cx),
            Some(project),
            "the Host should hold the windowless Project, so a window opened later reuses it"
        );
    });
}

#[gpui::test]
async fn test_live_updates_reach_every_device_that_loaded_the_thread(cx: &mut TestAppContext) {
    let threads_host = ThreadsHost::new(
        "test_live_updates_reach_every_device_that_loaded_the_thread",
        cx,
    )
    .await;
    let thread_id = threads_host.save_thread(Some("saved"), &[path!("/project")], None, false, cx);
    let phone = threads_host.connect_device(cx).await;
    let tablet = threads_host.connect_device(cx).await;
    for device in [&phone, &tablet] {
        device
            .request(load_request(thread_id))
            .await
            .expect("the Host should load the Thread");
        device.take_notifications();
    }
    let thread = threads_host
        .held_thread(thread_id, cx)
        .expect("the Host should hold the Thread");
    let session_id = thread.read_with(cx, |thread, _| thread.session_id().clone());
    let _turn = start_turn(&thread, cx);
    for device in [&phone, &tablet] {
        device.take_session_updates(&session_id_of(thread_id));
    }

    for update in [
        agent_text("Hel"),
        agent_text("lo"),
        acp::SessionUpdate::ToolCall(edit_tool_call()),
        acp::SessionUpdate::ToolCallUpdate(acp::ToolCallUpdate::new(
            "edit-1",
            acp::ToolCallUpdateFields::new().status(acp::ToolCallStatus::Completed),
        )),
    ] {
        cx.update(|cx| {
            threads_host
                .agent
                .stub
                .send_update(session_id.clone(), update, cx)
        });
        cx.run_until_parked();
    }

    for device in [&phone, &tablet] {
        assert_eq!(
            device.take_session_updates(&session_id_of(thread_id)),
            [
                agent_text("Hel"),
                agent_text("lo"),
                acp::SessionUpdate::ToolCall(edit_tool_call()),
                acp::SessionUpdate::ToolCallUpdate(acp::ToolCallUpdate::new(
                    "edit-1",
                    acp::ToolCallUpdateFields::new().status(acp::ToolCallStatus::Completed),
                )),
            ]
        );
    }
}

#[gpui::test]
async fn test_changed_files_lists_the_files_a_thread_changed(cx: &mut TestAppContext) {
    let threads_host =
        ThreadsHost::new("test_changed_files_lists_the_files_a_thread_changed", cx).await;
    let device = threads_host.connect_device(cx).await;
    let thread_id = threads_host.save_thread(Some("saved"), &[path!("/project")], None, false, cx);
    let request = ChangedFilesRequest {
        session_id: session_id_of(thread_id),
    };
    assert_eq!(
        device
            .request(request.clone())
            .await
            .map(|response| response.files),
        Ok(Vec::new()),
        "a Thread that isn't loaded has no unreviewed changes"
    );

    device
        .request(load_request(thread_id))
        .await
        .expect("the Host should load the Thread");
    let thread = threads_host
        .held_thread(thread_id, cx)
        .expect("the Host should hold the Thread");
    let (project, action_log) = thread.read_with(cx, |thread, _| {
        (thread.project().clone(), thread.action_log().clone())
    });
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/project/file.txt"), cx)
        })
        .await
        .expect("the file should open");
    // The agent's edit happens in one update, as agents make it, so that the action log
    // doesn't take it for the user's.
    cx.update(|cx| {
        action_log.update(cx, |action_log, cx| {
            action_log.buffer_read(buffer.clone(), cx)
        });
        buffer.update(cx, |buffer, cx| buffer.set_text("Hi\n", cx));
        action_log.update(cx, |action_log, cx| {
            action_log.buffer_edited(buffer.clone(), cx)
        });
    });
    cx.run_until_parked();

    assert_eq!(
        device.request(request).await.map(|response| response.files),
        Ok(vec![ChangedFile {
            path: PathBuf::from(path!("/project/file.txt")),
            lines_added: 1,
            lines_removed: 1,
        }])
    );
}

#[gpui::test]
async fn test_remote_project_that_needs_a_password_asks_to_connect_from_the_computer(
    cx: &mut TestAppContext,
) {
    let threads_host = ThreadsHost::new(
        "test_remote_project_that_needs_a_password_asks_to_connect_from_the_computer",
        cx,
    )
    .await;
    let device = threads_host.connect_device(cx).await;
    let connect_attempts = Arc::new(AtomicUsize::new(0));
    threads_host.host.update(cx, |host, cx| {
        let connect_attempts = connect_attempts.clone();
        host.threads().update(cx, |threads, _| {
            threads.set_remote_connector(Rc::new(move |_, _| {
                connect_attempts.fetch_add(1, Ordering::SeqCst);
                Task::ready(Err(InteractiveAuthRequired.into()))
            }));
        });
    });
    let thread_id = threads_host.save_thread(
        Some("remote"),
        &["/home/me/app"],
        Some(RemoteConnectionOptions::Ssh(SshConnectionOptions {
            host: "build-box".into(),
            ..Default::default()
        })),
        false,
        cx,
    );

    let error = device
        .request(acp::LoadSessionRequest::new(
            session_id_of(thread_id),
            "/home/me/app",
        ))
        .await
        .expect_err("the Host can't reach the remote Project");

    assert_eq!(connect_attempts.load(Ordering::SeqCst), 1);
    assert_eq!(error.code, REMOTE_PROJECT_UNAVAILABLE);
    assert!(
        error.message.contains("Connect from the computer"),
        "unexpected message: {}",
        error.message
    );
    assert_eq!(
        error.data,
        Some(json!({ "host": "build-box", "reason": "needs_authentication" }))
    );
    assert!(threads_host.held_thread(thread_id, cx).is_none());

    // The lists mark the Project, so the phone can explain it before the user picks it.
    let listed = device
        .request(acp::ListSessionsRequest::new())
        .await
        .expect("the Host should list sessions");
    let unavailable = listed
        .sessions
        .iter()
        .find(|session| session.session_id == session_id_of(thread_id))
        .and_then(|session| session.meta.as_ref())
        .and_then(|meta| meta.get("zed"))
        .map(|zed| zed["project"]["unavailable"].clone());
    assert_eq!(
        unavailable,
        Some(json!({ "reason": "needs_authentication", "message": error.message }))
    );
    let projects = device
        .request(ProjectsRequest {})
        .await
        .expect("the Host should list its Projects");
    assert_eq!(
        projects
            .projects
            .iter()
            .map(|project| project.unavailable.clone())
            .collect::<Vec<_>>(),
        [Some(UnavailableProject {
            reason: UnavailableReason::NeedsAuthentication,
            message: error.message.clone(),
        })]
    );
}

#[gpui::test]
async fn test_windowless_project_is_released_once_its_threads_are_closed_and_idle(
    cx: &mut TestAppContext,
) {
    let threads_host = ThreadsHost::new(
        "test_windowless_project_is_released_once_its_threads_are_closed_and_idle",
        cx,
    )
    .await;
    cx.update(|cx| {
        HostThreads::global(cx).update(cx, |host_threads, cx| host_threads.set_keep_alive(true, cx))
    });
    let device = threads_host.connect_device(cx).await;
    let thread_id = threads_host.save_thread(Some("saved"), &[path!("/project")], None, false, cx);
    device
        .request(load_request(thread_id))
        .await
        .expect("the Host should load the Thread");
    let thread = threads_host
        .held_thread(thread_id, cx)
        .expect("the Host should hold the Thread");
    let project = thread.read_with(cx, |thread, _| thread.project().downgrade());
    let _turn = start_turn(&thread, cx);

    device
        .request(acp::CloseSessionRequest::new(session_id_of(thread_id)))
        .await
        .expect("the Host should close the session");
    cx.run_until_parked();
    assert!(
        threads_host.held_thread(thread_id, cx).is_some(),
        "a running Thread should stay held after the device closes it"
    );

    end_turn(&threads_host.agent, &thread, cx);
    drop(thread);
    cx.run_until_parked();
    assert!(threads_host.held_thread(thread_id, cx).is_none());
    assert!(
        !project.is_upgradable(),
        "the windowless Project should be released"
    );
    assert_eq!(
        threads_host.agent.stub.shutdown_calls(),
        1,
        "the agent should be shut down with its Project"
    );
}

#[gpui::test]
async fn test_disconnecting_releases_the_threads_a_device_had_open(cx: &mut TestAppContext) {
    let threads_host = ThreadsHost::new(
        "test_disconnecting_releases_the_threads_a_device_had_open",
        cx,
    )
    .await;
    let device = threads_host.connect_device(cx).await;
    let thread_id = threads_host.save_thread(Some("saved"), &[path!("/project")], None, false, cx);
    device
        .request(load_request(thread_id))
        .await
        .expect("the Host should load the Thread");
    let project = threads_host
        .held_thread(thread_id, cx)
        .expect("the Host should hold the Thread")
        .read_with(cx, |thread, _| thread.project().downgrade());

    drop(device);
    cx.run_until_parked();

    assert!(threads_host.held_thread(thread_id, cx).is_none());
    assert!(
        !project.is_upgradable(),
        "the windowless Project should be released"
    );
}

// Steering and approving.

/// Saves a Thread and has each device load it, clearing what loading sent them.
async fn load_thread_on(
    threads_host: &ThreadsHost,
    devices: &[&TestDevice],
    cx: &mut TestAppContext,
) -> (ThreadId, Entity<AcpThread>) {
    let thread_id = threads_host.save_thread(Some("saved"), &[path!("/project")], None, false, cx);
    for device in devices {
        device
            .request(load_request(thread_id))
            .await
            .expect("the Host should load the Thread");
        device.take_notifications();
    }
    let thread = threads_host
        .held_thread(thread_id, cx)
        .expect("the Host should hold the Thread");
    (thread_id, thread)
}

fn prompt_request(thread_id: ThreadId, text: &str) -> acp::PromptRequest {
    acp::PromptRequest::new(session_id_of(thread_id), vec![text.into()])
}

fn answer(prompt: PermissionPrompt, option_id: &str) {
    prompt
        .1
        .respond(acp::RequestPermissionResponse::new(
            acp::RequestPermissionOutcome::Selected(acp::SelectedPermissionOutcome::new(
                option_id.to_string(),
            )),
        ))
        .expect("the device should send its answer");
}

fn run_tool_call() -> acp::ToolCallUpdate {
    acp::ToolCallUpdate::new(
        "run-1",
        acp::ToolCallUpdateFields::new()
            .title("Run cargo test".to_string())
            .kind(acp::ToolKind::Execute),
    )
}

/// The options an external agent such as Claude Code offers.
fn external_agent_options() -> acp_thread::PermissionOptions {
    acp_thread::PermissionOptions::Flat(vec![
        acp_v2::PermissionOption::new(
            "allow-once",
            "Allow",
            acp_v2::PermissionOptionKind::AllowOnce,
        ),
        acp_v2::PermissionOption::new(
            "allow-always",
            "Always allow",
            acp_v2::PermissionOptionKind::AllowAlways,
        ),
        acp_v2::PermissionOption::new(
            "reject-once",
            "Reject",
            acp_v2::PermissionOptionKind::RejectOnce,
        ),
    ])
}

fn request_authorization(
    thread: &Entity<AcpThread>,
    options: acp_thread::PermissionOptions,
    cx: &mut TestAppContext,
) -> (
    acp_thread::PermissionRequestId,
    Task<acp_thread::RequestPermissionOutcome>,
) {
    let request = thread.update(cx, |thread, cx| {
        thread.request_tool_call_authorization_with_id(
            run_tool_call(),
            options,
            acp_thread::AuthorizationKind::PermissionGrant,
            cx,
        )
    });
    cx.run_until_parked();
    request.expect("the Thread should ask for permission")
}

fn selected_option(
    outcome: acp_thread::RequestPermissionOutcome,
) -> Option<(String, acp_v2::PermissionOptionKind)> {
    match outcome {
        acp_thread::RequestPermissionOutcome::Selected(outcome) => {
            Some((outcome.option_id.0.to_string(), outcome.option_kind))
        }
        _ => None,
    }
}

fn run_tool_status(
    thread: &Entity<AcpThread>,
    cx: &mut TestAppContext,
) -> Option<acp_thread::ToolCallStatus> {
    thread.read_with(cx, |thread, _| {
        thread
            .tool_call(&acp_v2::ToolCallId::new("run-1"))
            .map(|(_, call)| call.status())
    })
}

fn option_summary(
    request: &acp::RequestPermissionRequest,
) -> Vec<(String, String, acp::PermissionOptionKind)> {
    request
        .options
        .iter()
        .map(|option| {
            (
                option.option_id.0.to_string(),
                option.name.clone(),
                option.kind,
            )
        })
        .collect()
}

fn zed_request_id(request: &acp::RequestPermissionRequest) -> String {
    request
        .meta
        .as_ref()
        .and_then(|meta| meta.get("zed"))
        .and_then(|zed| zed.get("requestId"))
        .and_then(|request_id| request_id.as_str())
        .unwrap_or_default()
        .to_string()
}

#[gpui::test]
async fn test_follow_up_to_an_idle_thread_starts_a_turn(cx: &mut TestAppContext) {
    let threads_host = ThreadsHost::new("test_follow_up_to_an_idle_thread_starts_a_turn", cx).await;
    let device = threads_host.connect_device(cx).await;
    let (thread_id, thread) = load_thread_on(&threads_host, &[&device], cx).await;

    let prompt = device.start_request(prompt_request(thread_id, "Fix the greeting"), cx);

    assert_eq!(
        thread.read_with(cx, |thread, _| thread.status()),
        acp_thread::ThreadStatus::Generating
    );
    assert_eq!(
        device.take_session_updates(&session_id_of(thread_id)),
        [user_text("Fix the greeting")],
        "the device's message should show like anyone else's"
    );
    assert!(thread.read_with(cx, |thread, _| thread.message_queue().is_empty()));

    end_turn(&threads_host.agent, &thread, cx);
    assert_eq!(
        prompt.await.map(|response| response.stop_reason),
        Ok(acp::StopReason::EndTurn),
        "the prompt should be answered when its turn ends"
    );
}

#[gpui::test]
async fn test_built_in_command_from_a_device_runs_and_the_rest_follows(cx: &mut TestAppContext) {
    let threads_host = ThreadsHost::new(
        "test_built_in_command_from_a_device_runs_and_the_rest_follows",
        cx,
    )
    .await;
    let device = threads_host.connect_device(cx).await;
    let (thread_id, thread) = load_thread_on(&threads_host, &[&device], cx).await;
    thread.update(cx, |thread, cx| {
        thread.update_available_commands(
            vec![acp_v2::AvailableCommand::Command(
                acp_v2::Command::new("compact", "").meta(acp_thread::meta_with_command_category(
                    acp_thread::CommandCategory::Native,
                )),
            )],
            cx,
        )
    });

    let prompt = device.start_request(prompt_request(thread_id, "/compact then add tests"), cx);

    assert_eq!(
        thread.read_with(cx, |thread, _| thread.status()),
        acp_thread::ThreadStatus::Generating,
        "the command should run"
    );
    assert_eq!(
        thread.read_with(cx, |thread, _| {
            thread
                .message_queue()
                .iter()
                .map(|entry| entry.content.clone())
                .collect::<Vec<_>>()
        }),
        [vec![acp_v2::ContentBlock::from("then add tests")]],
        "the rest of the message should wait for the command, like in the agent panel"
    );

    end_turn(&threads_host.agent, &thread, cx);
    assert_eq!(
        prompt.await.map(|response| response.stop_reason),
        Ok(acp::StopReason::EndTurn)
    );
    assert!(
        device
            .take_session_updates(&session_id_of(thread_id))
            .contains(&user_text("then add tests")),
        "the rest should go out once the command's turn ends"
    );
}

#[gpui::test]
async fn test_follow_up_to_a_running_thread_is_queued_and_shown_everywhere(
    cx: &mut TestAppContext,
) {
    let threads_host = ThreadsHost::new(
        "test_follow_up_to_a_running_thread_is_queued_and_shown_everywhere",
        cx,
    )
    .await;
    let phone = threads_host.connect_device(cx).await;
    let tablet = threads_host.connect_device(cx).await;
    let (thread_id, thread) = load_thread_on(&threads_host, &[&phone, &tablet], cx).await;
    let _turn = start_turn(&thread, cx);
    phone.take_notifications();
    tablet.take_notifications();

    let response = phone
        .request(prompt_request(thread_id, "Then add tests"))
        .await
        .expect("the Host should queue the message");
    cx.run_until_parked();

    assert_eq!(response.stop_reason, acp::StopReason::EndTurn);
    assert_eq!(
        response.meta.and_then(|meta| meta.get("zed").cloned()),
        Some(json!({ "queuedMessageId": 0 }))
    );
    // The agent panel shows the Thread's queue.
    assert_eq!(
        thread.read_with(cx, |thread, _| {
            thread
                .message_queue()
                .iter()
                .map(|entry| entry.content.clone())
                .collect::<Vec<_>>()
        }),
        [vec![acp_v2::ContentBlock::from("Then add tests")]]
    );
    for device in [&phone, &tablet] {
        assert_eq!(
            device.take_queue_updates(&session_id_of(thread_id)),
            [MessageQueueNotification {
                session_id: session_id_of(thread_id),
                messages: vec![QueuedMessage {
                    id: 0,
                    content: vec!["Then add tests".into()],
                }],
                paused: false,
            }]
        );
        device.take_session_updates(&session_id_of(thread_id));
    }

    end_turn(&threads_host.agent, &thread, cx);

    assert_eq!(
        thread.read_with(cx, |thread, _| thread.status()),
        acp_thread::ThreadStatus::Generating,
        "the queued message should start the next turn"
    );
    for device in [&phone, &tablet] {
        assert_eq!(
            device.take_queue_updates(&session_id_of(thread_id)),
            [MessageQueueNotification {
                session_id: session_id_of(thread_id),
                messages: Vec::new(),
                paused: false,
            }]
        );
        assert_eq!(
            device.take_session_updates(&session_id_of(thread_id)),
            [user_text("Then add tests")]
        );
    }
}

#[gpui::test]
async fn test_stopping_from_a_device_stops_the_thread(cx: &mut TestAppContext) {
    let threads_host = ThreadsHost::new("test_stopping_from_a_device_stops_the_thread", cx).await;
    let device = threads_host.connect_device(cx).await;
    let (thread_id, thread) = load_thread_on(&threads_host, &[&device], cx).await;
    let prompt = device.start_request(prompt_request(thread_id, "Fix the greeting"), cx);
    assert_eq!(
        thread.read_with(cx, |thread, _| thread.status()),
        acp_thread::ThreadStatus::Generating
    );

    device
        .connection
        .send_notification(acp::CancelNotification::new(session_id_of(thread_id)))
        .expect("the device should send the cancellation");
    cx.run_until_parked();

    assert_eq!(
        thread.read_with(cx, |thread, _| thread.status()),
        acp_thread::ThreadStatus::Idle
    );
    assert!(
        thread.read_with(cx, |thread, _| thread.message_queue().is_paused()),
        "like the agent panel's Stop, stopping should hold back the queue"
    );
    assert_eq!(
        prompt.await.map(|response| response.stop_reason),
        Ok(acp::StopReason::Cancelled)
    );
}

#[gpui::test]
async fn test_permission_request_reaches_every_device_and_the_first_answer_wins(
    cx: &mut TestAppContext,
) {
    let threads_host = ThreadsHost::new(
        "test_permission_request_reaches_every_device_and_the_first_answer_wins",
        cx,
    )
    .await;
    let phone = threads_host.connect_device(cx).await;
    let tablet = threads_host.connect_device(cx).await;
    let (thread_id, thread) = load_thread_on(&threads_host, &[&phone, &tablet], cx).await;
    let _turn = start_turn(&thread, cx);

    let (request_id, outcome) = request_authorization(&thread, external_agent_options(), cx);

    let mut phone_prompts = phone.take_permission_prompts();
    let tablet_prompts = tablet.take_permission_prompts();
    for prompts in [&phone_prompts, &tablet_prompts] {
        let [(request, _)] = prompts.as_slice() else {
            panic!(
                "every device should get the request once, got {}",
                prompts.len()
            );
        };
        assert_eq!(request.session_id, session_id_of(thread_id));
        assert_eq!(
            request.tool_call.tool_call_id,
            acp::ToolCallId::new("run-1")
        );
        assert_eq!(
            request.tool_call.fields.title.as_deref(),
            Some("Run cargo test")
        );
        assert_eq!(
            option_summary(request),
            [
                (
                    "allow-once".into(),
                    "Allow".into(),
                    acp::PermissionOptionKind::AllowOnce
                ),
                (
                    "allow-always".into(),
                    "Always allow".into(),
                    acp::PermissionOptionKind::AllowAlways
                ),
                (
                    "reject-once".into(),
                    "Reject".into(),
                    acp::PermissionOptionKind::RejectOnce
                ),
            ]
        );
    }
    let request_id_string = zed_request_id(&tablet_prompts[0].0);
    assert!(!request_id_string.is_empty());

    answer(phone_prompts.remove(0), "allow-always");
    cx.run_until_parked();

    assert_eq!(
        selected_option(outcome.await),
        Some((
            "allow-always".into(),
            acp_v2::PermissionOptionKind::AllowAlways
        )),
        "the agent should get the device's answer"
    );
    assert!(
        thread.read_with(cx, |thread, _| thread
            .permission_request(request_id)
            .is_none()),
        "the prompt should be resolved for the agent panel too"
    );
    assert_eq!(
        tablet.take_withdrawals(),
        [PermissionWithdrawnNotification {
            session_id: session_id_of(thread_id),
            tool_call_id: acp::ToolCallId::new("run-1"),
            request_id: request_id_string,
        }]
    );
    assert_eq!(
        phone.take_withdrawals(),
        [],
        "the device that answered knows"
    );

    let status = run_tool_status(&thread, cx);
    for prompt in tablet_prompts {
        answer(prompt, "reject-once");
    }
    cx.run_until_parked();
    assert_eq!(
        run_tool_status(&thread, cx),
        status,
        "a second answer should be ignored"
    );
    assert_ne!(status, Some(acp_thread::ToolCallStatus::Rejected));
}

#[gpui::test]
async fn test_answer_in_the_agent_panel_withdraws_the_devices_prompts(cx: &mut TestAppContext) {
    let threads_host = ThreadsHost::new(
        "test_answer_in_the_agent_panel_withdraws_the_devices_prompts",
        cx,
    )
    .await;
    let phone = threads_host.connect_device(cx).await;
    let (thread_id, thread) = load_thread_on(&threads_host, &[&phone], cx).await;
    let _turn = start_turn(&thread, cx);
    let (request_id, outcome) = request_authorization(&thread, external_agent_options(), cx);

    // A device that loads the Thread while the prompt is open gets it too.
    let tablet = threads_host.connect_device(cx).await;
    tablet
        .request(load_request(thread_id))
        .await
        .expect("the Host should load the Thread");
    cx.run_until_parked();
    let phone_prompts = phone.take_permission_prompts();
    let tablet_prompts = tablet.take_permission_prompts();
    assert_eq!(phone_prompts.len(), 1);
    assert_eq!(tablet_prompts.len(), 1);

    // What the agent panel does when the user clicks Allow.
    thread.update(cx, |thread, cx| {
        thread.authorize_permission_request(
            request_id,
            acp_thread::SelectedPermissionOutcome::new(
                acp_v2::PermissionOptionId::new("allow-once"),
                acp_v2::PermissionOptionKind::AllowOnce,
            ),
            cx,
        )
    });
    cx.run_until_parked();

    for device in [&phone, &tablet] {
        assert_eq!(
            device
                .take_withdrawals()
                .into_iter()
                .map(|withdrawal| withdrawal.tool_call_id)
                .collect::<Vec<_>>(),
            [acp::ToolCallId::new("run-1")]
        );
    }

    let status = run_tool_status(&thread, cx);
    for prompt in phone_prompts {
        answer(prompt, "reject-once");
    }
    cx.run_until_parked();
    assert_eq!(
        selected_option(outcome.await),
        Some(("allow-once".into(), acp_v2::PermissionOptionKind::AllowOnce))
    );
    assert_eq!(
        run_tool_status(&thread, cx),
        status,
        "a device's late answer should be ignored"
    );
}

#[gpui::test]
async fn test_always_allow_from_a_device_answers_like_the_agent_panel(cx: &mut TestAppContext) {
    let threads_host = ThreadsHost::new(
        "test_always_allow_from_a_device_answers_like_the_agent_panel",
        cx,
    )
    .await;
    let device = threads_host.connect_device(cx).await;
    let (_, thread) = load_thread_on(&threads_host, &[&device], cx).await;
    let _turn = start_turn(&thread, cx);
    let choice = |allow: (&str, acp_v2::PermissionOptionKind),
                  deny: (&str, acp_v2::PermissionOptionKind),
                  label: &str| acp_thread::PermissionOptionChoice {
        allow: acp_v2::PermissionOption::new(allow.0.to_string(), label, allow.1),
        deny: acp_v2::PermissionOption::new(deny.0.to_string(), label, deny.1),
        sub_patterns: Vec::new(),
    };
    // The choices Zed's agent offers for a terminal command. Its "always" answers are saved to
    // the user's settings by the agent, from the outcome it receives.
    let options = acp_thread::PermissionOptions::Dropdown(vec![
        choice(
            (
                "always_allow:terminal",
                acp_v2::PermissionOptionKind::AllowAlways,
            ),
            (
                "always_deny:terminal",
                acp_v2::PermissionOptionKind::RejectAlways,
            ),
            "Always for terminal",
        ),
        choice(
            ("allow", acp_v2::PermissionOptionKind::AllowOnce),
            ("deny", acp_v2::PermissionOptionKind::RejectOnce),
            "Only this time",
        ),
    ]);
    let panel_always_allow = options
        .first_option_of_kind(acp_v2::PermissionOptionKind::AllowAlways)
        .map(|option| (option.option_id.0.to_string(), option.kind.clone()))
        .expect("the panel offers always allow");
    let (_, outcome) = request_authorization(&thread, options, cx);

    let mut prompts = device.take_permission_prompts();
    assert_eq!(prompts.len(), 1);
    assert_eq!(
        option_summary(&prompts[0].0),
        [
            (
                "allow".into(),
                "Allow once".into(),
                acp::PermissionOptionKind::AllowOnce
            ),
            (
                "always_allow:terminal".into(),
                "Always for terminal".into(),
                acp::PermissionOptionKind::AllowAlways
            ),
            (
                "deny".into(),
                "Deny".into(),
                acp::PermissionOptionKind::RejectOnce
            ),
        ]
    );

    answer(prompts.remove(0), "always_allow:terminal");
    cx.run_until_parked();

    match outcome.await {
        acp_thread::RequestPermissionOutcome::Selected(selected) => {
            assert_eq!(
                (selected.option_id.0.to_string(), selected.option_kind),
                panel_always_allow
            );
            assert!(
                selected.params.is_none(),
                "the panel's always allow carries no command patterns"
            );
        }
        other => panic!("expected the device's answer, got {other:?}"),
    }
}

#[gpui::test]
async fn test_device_answers_a_v2_agents_permission_request(cx: &mut TestAppContext) {
    let threads_host =
        ThreadsHost::new("test_device_answers_a_v2_agents_permission_request", cx).await;
    let device = threads_host.connect_device(cx).await;
    let (_, thread) = load_thread_on(&threads_host, &[&device], cx).await;
    let _turn = start_turn(&thread, cx);
    let agent_session_id = thread.read_with(cx, |thread, _| thread.session_id().clone());

    let (_, outcome) = thread
        .update(cx, |thread, cx| {
            thread.request_permission(
                acp_v2::RequestPermissionRequest::new(
                    agent_session_id,
                    "Read your SSH keys?",
                    vec![
                        acp_v2::PermissionOption::new(
                            "yes",
                            "Yes",
                            acp_v2::PermissionOptionKind::AllowOnce,
                        ),
                        acp_v2::PermissionOption::new(
                            "no",
                            "No",
                            acp_v2::PermissionOptionKind::RejectOnce,
                        ),
                    ],
                ),
                cx,
            )
        })
        .expect("the Thread should ask for permission");
    cx.run_until_parked();

    let mut prompts = device.take_permission_prompts();
    assert_eq!(prompts.len(), 1);
    let request = &prompts[0].0;
    assert_eq!(
        request.tool_call.tool_call_id,
        acp::ToolCallId::new(format!("permission-{}", zed_request_id(request)))
    );
    assert_eq!(
        request.tool_call.fields.title.as_deref(),
        Some("Read your SSH keys?")
    );
    assert_eq!(
        option_summary(request),
        [
            (
                "yes".into(),
                "Yes".into(),
                acp::PermissionOptionKind::AllowOnce
            ),
            (
                "no".into(),
                "No".into(),
                acp::PermissionOptionKind::RejectOnce
            ),
        ]
    );

    answer(prompts.remove(0), "yes");
    cx.run_until_parked();

    match outcome.await {
        acp_v2::RequestPermissionOutcome::Selected(selected) => {
            assert_eq!(selected.option_id, acp_v2::PermissionOptionId::new("yes"));
        }
        other => panic!("expected the device's answer, got {other:?}"),
    }
}

// Starting Threads.

fn build_box() -> RemoteConnectionOptions {
    RemoteConnectionOptions::Ssh(SshConnectionOptions {
        host: "build-box".into(),
        ..Default::default()
    })
}

fn local_project_id(paths: &[&str]) -> String {
    ProjectLocation {
        paths: PathList::new(paths),
        remote: None,
    }
    .id()
}

/// A row of Open Recent: the folders to reopen, and the repositories they belong to.
fn recent_project(
    id: i64,
    paths: &[&str],
    identity_paths: &[&str],
    remote: Option<RemoteConnectionOptions>,
) -> RecentWorkspace {
    RecentWorkspace {
        workspace_id: WorkspaceId::from_i64(id),
        location: match remote {
            Some(options) => SerializedWorkspaceLocation::Remote(options),
            None => SerializedWorkspaceLocation::Local,
        },
        paths: PathList::new(paths),
        identity_paths: PathList::new(identity_paths),
        path_style: None,
        timestamp: Utc::now(),
    }
}

impl ThreadsHost {
    /// Sets Open Recent's list and configures the external agents `stub` (the scripted agent)
    /// and `claude-acp`.
    fn set_known_projects(&self, recent: Vec<RecentWorkspace>, cx: &mut TestAppContext) {
        self.host.update(cx, |host, cx| {
            host.threads().update(cx, |threads, _| {
                threads.set_recent_projects(Rc::new(move |_| Task::ready(Ok(recent.clone()))));
            });
        });
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.agent_servers = Some(
                        serde_json::from_value(json!({
                            "stub": { "type": "custom", "command": "stub-agent" },
                            "claude-acp": { "type": "registry" },
                        }))
                        .expect("valid agent settings"),
                    );
                });
            });
        });
    }

    fn set_agent(
        &self,
        agent: impl AgentConnection + Clone + Send + 'static,
        cx: &mut TestAppContext,
    ) {
        self.host.update(cx, |host, cx| {
            host.threads().update(cx, |threads, _| {
                threads.set_agent_servers(Rc::new(move |_, _| {
                    Ok(Rc::new(StubAgentServer::new(agent.clone())) as Rc<dyn AgentServer>)
                }));
            });
        });
    }

    fn held_projects(&self, cx: &mut TestAppContext) -> usize {
        cx.update(|cx| HostThreads::global(cx).read(cx).held_projects().count())
    }

    /// The agent running the Thread that `session/new` answered with.
    fn agent_of(
        &self,
        response: &acp::NewSessionResponse,
        cx: &mut TestAppContext,
    ) -> Option<AgentId> {
        cx.update(|cx| {
            ThreadMetadataStore::global(cx)
                .read(cx)
                .entries()
                .find(|metadata| {
                    metadata.thread_id.to_key_string() == response.session_id.0.as_ref()
                })
                .map(|metadata| metadata.agent_id.clone())
        })
    }

    fn metadata(&self, thread_id: ThreadId, cx: &mut TestAppContext) -> Option<ThreadMetadata> {
        cx.update(|cx| {
            ThreadMetadataStore::global(cx)
                .read(cx)
                .entry(thread_id)
                .cloned()
        })
    }
}

fn new_session_request(
    cwd: &str,
    project_id: Option<&str>,
    agent: Option<&str>,
) -> acp::NewSessionRequest {
    let mut meta = acp::Meta::new();
    meta.insert(
        "zed".into(),
        json!({ "projectId": project_id, "agent": agent }),
    );
    acp::NewSessionRequest::new(cwd).meta(meta)
}

async fn start_thread_on(
    threads_host: &ThreadsHost,
    device: &TestDevice,
    cx: &mut TestAppContext,
) -> (ThreadId, Entity<AcpThread>, acp::NewSessionResponse) {
    let response = device
        .request(new_session_request(
            path!("/project"),
            Some(&local_project_id(&[path!("/project")])),
            Some("stub"),
        ))
        .await
        .expect("the Host should start a Thread");
    let thread_id = cx
        .update(|cx| {
            ThreadMetadataStore::global(cx)
                .read(cx)
                .entries()
                .find(|metadata| {
                    metadata.thread_id.to_key_string() == response.session_id.0.as_ref()
                })
                .map(|metadata| metadata.thread_id)
        })
        .expect("the new Thread should be in the threads sidebar's store");
    let thread = threads_host
        .held_thread(thread_id, cx)
        .expect("the Host should hold the new Thread while the device has it open");
    (thread_id, thread, response)
}

#[gpui::test]
async fn test_projects_list_open_recent_and_the_projects_of_threads(cx: &mut TestAppContext) {
    let threads_host = ThreadsHost::new(
        "test_projects_list_open_recent_and_the_projects_of_threads",
        cx,
    )
    .await;
    threads_host.set_known_projects(
        vec![
            recent_project(1, &[path!("/project")], &[path!("/project")], None),
            // A git worktree of /repo, which Open Recent shows as /repo but reopens as itself.
            recent_project(2, &[path!("/repo-feature")], &[path!("/repo")], None),
            recent_project(3, &["/home/me/app"], &["/home/me/app"], Some(build_box())),
        ],
        cx,
    );
    // Threads in a recent Project don't add it again, nor do archived Threads and drafts.
    threads_host.save_thread(Some("in-recent"), &[path!("/project")], None, false, cx);
    threads_host.save_thread(
        Some("in-remote"),
        &["/home/me/app"],
        Some(build_box()),
        false,
        cx,
    );
    threads_host.save_thread(Some("archived"), &[path!("/archived")], None, true, cx);
    threads_host.save_thread(None, &[path!("/draft")], None, false, cx);
    threads_host.save_thread(Some("other"), &[path!("/other")], None, false, cx);
    let device = threads_host.connect_device(cx).await;

    let response = device
        .request(ProjectsRequest {})
        .await
        .expect("the Host should list its Projects");

    assert_eq!(
        response.projects,
        [
            KnownProject {
                id: local_project_id(&[path!("/project")]),
                name: "project".into(),
                paths: vec![PathBuf::from(path!("/project"))],
                remote: None,
                unavailable: None,
            },
            KnownProject {
                id: local_project_id(&[path!("/repo-feature")]),
                name: "repo".into(),
                paths: vec![PathBuf::from(path!("/repo-feature"))],
                remote: None,
                unavailable: None,
            },
            KnownProject {
                id: ProjectLocation {
                    paths: PathList::new(&["/home/me/app"]),
                    remote: Some(build_box()),
                }
                .id(),
                name: "app".into(),
                paths: vec![PathBuf::from("/home/me/app")],
                remote: Some(RemoteHost {
                    kind: RemoteKind::Ssh,
                    name: "build-box".into(),
                }),
                unavailable: None,
            },
            KnownProject {
                id: local_project_id(&[path!("/other")]),
                name: "other".into(),
                paths: vec![PathBuf::from(path!("/other"))],
                remote: None,
                unavailable: None,
            },
        ]
    );
}

#[gpui::test]
async fn test_agents_list_zeds_agent_and_the_configured_agents(cx: &mut TestAppContext) {
    let threads_host =
        ThreadsHost::new("test_agents_list_zeds_agent_and_the_configured_agents", cx).await;
    threads_host.set_known_projects(Vec::new(), cx);
    let device = threads_host.connect_device(cx).await;

    let response = device
        .request(AgentsRequest {})
        .await
        .expect("the Host should list its agents");

    assert_eq!(
        response.agents,
        [
            AvailableAgent {
                id: "Zed Agent".into(),
                name: "Zed Agent".into(),
            },
            AvailableAgent {
                id: "claude-acp".into(),
                name: "claude-acp".into(),
            },
            AvailableAgent {
                id: "stub".into(),
                name: "stub".into(),
            },
        ]
    );
}

#[gpui::test]
async fn test_thread_started_in_a_project_with_no_window_reaches_every_list(
    cx: &mut TestAppContext,
) {
    let threads_host = ThreadsHost::new(
        "test_thread_started_in_a_project_with_no_window_reaches_every_list",
        cx,
    )
    .await;
    threads_host.set_known_projects(
        vec![recent_project(
            1,
            &[path!("/project")],
            &[path!("/project")],
            None,
        )],
        cx,
    );
    let device = threads_host.connect_device(cx).await;
    let other_device = threads_host.connect_device(cx).await;

    let (thread_id, thread, _) = start_thread_on(&threads_host, &device, cx).await;

    assert!(
        cx.windows().is_empty(),
        "starting a Thread shouldn't open a window"
    );
    let project = thread.read_with(cx, |thread, _| thread.project().clone());
    cx.update(|cx| {
        assert_eq!(
            HostThreads::global(cx)
                .read(cx)
                .held_local_project(&PathList::new(&[path!("/project")]), cx),
            Some(project),
            "the Host should hold the windowless Project, so a window opened later reuses it"
        );
    });

    let prompt = device.start_request(prompt_request(thread_id, "Fix the greeting"), cx);
    let listed = other_device
        .request(acp::ListSessionsRequest::new())
        .await
        .expect("the Host should list sessions");
    assert_eq!(
        listed
            .sessions
            .iter()
            .map(|session| (session.session_id.clone(), session.cwd.clone()))
            .collect::<Vec<_>>(),
        [(session_id_of(thread_id), PathBuf::from(path!("/project")))],
        "other devices should list the new Thread once it has a message"
    );
    let metadata = threads_host
        .metadata(thread_id, cx)
        .expect("the threads sidebar's store should have the Thread");
    assert_eq!(
        metadata.folder_paths(),
        &PathList::new(&[path!("/project")])
    );
    assert_eq!(metadata.agent_id, AgentId::new("stub"));
    assert!(!metadata.archived && !metadata.is_draft());
    assert!(
        other_device
            .take_notifications()
            .contains(&DeviceNotification::ThreadStatus(
                ThreadStatusNotification {
                    session_id: session_id_of(thread_id),
                    status: ThreadStatus::Running,
                }
            )),
        "other devices should see the new Thread running"
    );

    end_turn(&threads_host.agent, &thread, cx);
    assert_eq!(
        prompt.await.map(|response| response.stop_reason),
        Ok(acp::StopReason::EndTurn)
    );
}

#[gpui::test]
async fn test_opening_the_project_later_shows_the_started_thread_in_its_agent_panel(
    cx: &mut TestAppContext,
) {
    let threads_host = ThreadsHost::new(
        "test_opening_the_project_later_shows_the_started_thread_in_its_agent_panel",
        cx,
    )
    .await;
    cx.update(|cx| {
        agent::ThreadStore::init_global(cx);
        language_model::LanguageModelRegistry::test(cx);
        agent_ui::test_support::init_host_threads(cx);
    });
    threads_host.set_known_projects(
        vec![recent_project(
            1,
            &[path!("/project")],
            &[path!("/project")],
            None,
        )],
        cx,
    );
    // The panel attaches to a live Thread on the same connection. A plain stub's Threads point
    // at that connection; `HistoryAgent`'s point at the stub inside it.
    threads_host.set_agent(StubAgentConnection::new(), cx);
    let device = threads_host.connect_device(cx).await;
    let (thread_id, thread, _) = start_thread_on(&threads_host, &device, cx).await;
    let _prompt = device.start_request(prompt_request(thread_id, "Fix the greeting"), cx);

    let OpenResult {
        window, workspace, ..
    } = cx
        .update(|cx| {
            workspace::open_paths(
                &[PathBuf::from(path!("/project"))],
                threads_host.app_state.clone(),
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .expect("the Project should open");
    let mut window_cx = VisualTestContext::from_window(window.into(), cx);
    let panel = agent_ui::test_support::add_agent_panel(&workspace, &mut window_cx);

    let thread_project = thread.read_with(cx, |thread, _| thread.project().clone());
    workspace.read_with(cx, |workspace, _| {
        assert_eq!(
            workspace.project(),
            &thread_project,
            "the window should show the Project the Thread runs in"
        );
    });
    cx.update(|cx| {
        assert_eq!(
            agent_ui::test_support::shown_thread(&panel, thread_id, cx),
            Some(thread.clone()),
            "the agent panel should show the running Thread"
        );
    });
}

#[gpui::test]
async fn test_new_thread_rejects_unknown_projects_and_agents(cx: &mut TestAppContext) {
    let threads_host =
        ThreadsHost::new("test_new_thread_rejects_unknown_projects_and_agents", cx).await;
    threads_host.set_known_projects(
        vec![recent_project(
            1,
            &[path!("/project")],
            &[path!("/project")],
            None,
        )],
        cx,
    );
    let device = threads_host.connect_device(cx).await;

    let unknown_project = device
        .request(new_session_request(
            path!("/project"),
            Some("nope"),
            Some("stub"),
        ))
        .await
        .expect_err("there's no such Project");
    assert_eq!(unknown_project.code, ErrorCode::RESOURCE_NOT_FOUND);

    let unknown_agent = device
        .request(new_session_request(
            path!("/project"),
            Some(&local_project_id(&[path!("/project")])),
            Some("nope"),
        ))
        .await
        .expect_err("there's no such agent");
    assert_eq!(unknown_agent.code, ErrorCode::INVALID_PARAMS);

    assert_eq!(threads_host.held_projects(cx), 0);

    let mut by_folder = acp::NewSessionRequest::new(path!("/project"));
    let mut meta = acp::Meta::new();
    meta.insert("zed".into(), json!({ "agent": "stub" }));
    by_folder = by_folder.meta(meta);
    device
        .request(by_folder)
        .await
        .expect("a plain ACP client can name a local Project by its folder");
    assert_eq!(threads_host.held_projects(cx), 1);
}

#[gpui::test]
async fn test_new_thread_without_an_agent_uses_the_agent_new_threads_use_in_zed(
    cx: &mut TestAppContext,
) {
    let threads_host = ThreadsHost::new(
        "test_new_thread_without_an_agent_uses_the_agent_new_threads_use_in_zed",
        cx,
    )
    .await;
    threads_host.set_known_projects(
        vec![recent_project(
            1,
            &[path!("/project")],
            &[path!("/project")],
            None,
        )],
        cx,
    );
    threads_host.host.update(cx, |host, cx| {
        host.threads().update(cx, |threads, _| {
            threads.set_agent_servers(Rc::new(|agent, _| {
                let connection = StubAgentConnection::new().with_agent_id(agent.id());
                Ok(
                    Rc::new(StubAgentServer::new(connection).with_connection_agent_id())
                        as Rc<dyn AgentServer>,
                )
            }));
        });
    });
    let device = threads_host.connect_device(cx).await;
    let request = || {
        new_session_request(
            path!("/project"),
            Some(&local_project_id(&[path!("/project")])),
            None,
        )
    };

    let first_configured = device
        .request(request())
        .await
        .expect("the Host should start a Thread with the first configured agent");
    assert_eq!(
        threads_host.agent_of(&first_configured, cx),
        Some(AgentId::new("claude-acp")),
        "without a last-used agent, the first agent in `agent_servers` by ID should run the Thread"
    );

    agent_ui::test_support::set_last_used_agent(AgentId::new("stub"), cx).await;
    let last_used = device
        .request(request())
        .await
        .expect("the Host should start a Thread with the last-used agent");
    assert_eq!(
        threads_host.agent_of(&last_used, cx),
        Some(AgentId::new("stub")),
        "the agent used last should run the Thread"
    );

    agent_ui::test_support::set_last_used_agent(AgentId::new("uninstalled-agent"), cx).await;
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| settings.agent_servers = None);
        });
    });
    let no_agent = device
        .request(request())
        .await
        .expect_err("there's no agent to start the Thread with");
    assert_eq!(no_agent.code, ErrorCode::INVALID_PARAMS);
}

#[gpui::test]
async fn test_remote_project_that_needs_a_password_cant_start_a_thread(cx: &mut TestAppContext) {
    let threads_host = ThreadsHost::new(
        "test_remote_project_that_needs_a_password_cant_start_a_thread",
        cx,
    )
    .await;
    threads_host.set_known_projects(
        vec![recent_project(
            1,
            &["/home/me/app"],
            &["/home/me/app"],
            Some(build_box()),
        )],
        cx,
    );
    threads_host.host.update(cx, |host, cx| {
        host.threads().update(cx, |threads, _| {
            threads.set_remote_connector(Rc::new(move |_, _| {
                Task::ready(Err(InteractiveAuthRequired.into()))
            }));
        });
    });
    let device = threads_host.connect_device(cx).await;
    let project_id = ProjectLocation {
        paths: PathList::new(&["/home/me/app"]),
        remote: Some(build_box()),
    }
    .id();

    let error = device
        .request(new_session_request(
            "/home/me/app",
            Some(&project_id),
            Some("stub"),
        ))
        .await
        .expect_err("the Host can't reach the remote Project");

    assert_eq!(error.code, REMOTE_PROJECT_UNAVAILABLE);
    assert!(
        error.message.contains("Connect from the computer"),
        "unexpected message: {}",
        error.message
    );
    assert_eq!(threads_host.held_projects(cx), 0);
}

/// A Thread whose connection is `connection` itself. `StubAgentConnection` makes Threads that
/// point at the stub, which would hide a wrapper's modes and options.
fn new_thread_on(
    connection: Rc<dyn AgentConnection>,
    project: Entity<Project>,
    work_dirs: PathList,
    cx: &mut App,
) -> Entity<AcpThread> {
    let action_log = cx.new(|_| action_log::ActionLog::new(project.clone()));
    cx.new(|cx| {
        AcpThread::new(
            None,
            None,
            Some(work_dirs),
            connection,
            project,
            action_log,
            acp_v2::SessionId::new(uuid::Uuid::new_v4().to_string()),
            watch::Receiver::constant(acp_v2::PromptCapabilities::new()),
            cx,
        )
    })
}

/// An agent with modes and models but no configuration options, like many ACP agents.
#[derive(Clone)]
struct ModesAgent {
    stub: StubAgentConnection,
    mode: Arc<parking_lot::Mutex<String>>,
    model: Arc<parking_lot::Mutex<String>>,
}

impl ModesAgent {
    fn new() -> Self {
        Self {
            stub: StubAgentConnection::new(),
            mode: Arc::new(parking_lot::Mutex::new("ask".into())),
            model: Arc::new(parking_lot::Mutex::new("fast".into())),
        }
    }

    fn model_info(id: &str, name: &str) -> AgentModelInfo {
        AgentModelInfo {
            id: AgentModelId::new(id.to_string()),
            name: name.to_string().into(),
            description: None,
            icon: None,
            is_latest: false,
            cost: None,
            disabled: None,
        }
    }
}

impl AgentConnection for ModesAgent {
    fn agent_id(&self) -> AgentId {
        self.stub.agent_id()
    }

    fn telemetry_id(&self) -> SharedString {
        "modes".into()
    }

    fn new_session(
        self: Rc<Self>,
        project: Entity<Project>,
        work_dirs: PathList,
        cx: &mut App,
    ) -> Task<anyhow::Result<Entity<AcpThread>>> {
        Task::ready(Ok(new_thread_on(self, project, work_dirs, cx)))
    }

    fn auth_methods(&self) -> &[acp_v2::AuthMethod] {
        &[]
    }

    fn authenticate(
        &self,
        _method: acp_v2::AuthMethodId,
        _cx: &mut App,
    ) -> Task<anyhow::Result<()>> {
        Task::ready(Ok(()))
    }

    fn prompt(
        &self,
        params: acp_v2::PromptRequest,
        cx: &mut App,
    ) -> Task<anyhow::Result<acp::PromptResponse>> {
        self.stub.prompt(params, cx)
    }

    fn cancel(&self, session_id: &acp_v2::SessionId, cx: &mut App) -> anyhow::Result<()> {
        self.stub.cancel(session_id, cx)
    }

    fn session_modes(
        &self,
        _session_id: &acp_v2::SessionId,
        _cx: &App,
    ) -> Option<Rc<dyn AgentSessionModes>> {
        Some(Rc::new(self.clone()))
    }

    fn model_selector(
        &self,
        _session_id: &acp_v2::SessionId,
    ) -> Option<Rc<dyn AgentModelSelector>> {
        Some(Rc::new(self.clone()))
    }

    fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
        self
    }
}

impl AgentSessionModes for ModesAgent {
    fn current_mode(&self) -> acp_v2::SessionConfigValueId {
        acp_v2::SessionConfigValueId::new(self.mode.lock().clone())
    }

    fn all_modes(&self) -> Vec<acp_v2::SessionConfigSelectOption> {
        vec![
            acp_v2::SessionConfigSelectOption::new("ask", "Ask"),
            acp_v2::SessionConfigSelectOption::new("write", "Write"),
        ]
    }

    fn set_mode(
        &self,
        mode: acp_v2::SessionConfigValueId,
        _cx: &mut App,
    ) -> Task<anyhow::Result<()>> {
        *self.mode.lock() = mode.0.to_string();
        Task::ready(Ok(()))
    }
}

impl AgentModelSelector for ModesAgent {
    fn list_models(&self, _cx: &mut App) -> Task<anyhow::Result<AgentModelList>> {
        Task::ready(Ok(AgentModelList::Flat(vec![
            Self::model_info("fast", "Fast"),
            Self::model_info("smart", "Smart"),
        ])))
    }

    fn select_model(&self, model_id: AgentModelId, _cx: &mut App) -> Task<anyhow::Result<()>> {
        *self.model.lock() = model_id.to_string();
        Task::ready(Ok(()))
    }

    fn selected_model(&self, _cx: &mut App) -> Task<anyhow::Result<AgentModelInfo>> {
        let model = self.model.lock().clone();
        Task::ready(Ok(Self::model_info(&model, &model)))
    }
}

fn mode_and_model_options(mode: &str, model: &str) -> Vec<acp::SessionConfigOption> {
    vec![
        acp::SessionConfigOption::select(
            "mode",
            "Mode",
            mode.to_string(),
            vec![
                acp::SessionConfigSelectOption::new("ask", "Ask"),
                acp::SessionConfigSelectOption::new("write", "Write"),
            ],
        )
        .category(acp::SessionConfigOptionCategory::Mode),
        acp::SessionConfigOption::select(
            "model",
            "Model",
            model.to_string(),
            vec![
                acp::SessionConfigSelectOption::new("fast", "Fast"),
                acp::SessionConfigSelectOption::new("smart", "Smart"),
            ],
        )
        .category(acp::SessionConfigOptionCategory::Model),
    ]
}

#[gpui::test]
async fn test_mode_and_model_are_chosen_through_config_options(cx: &mut TestAppContext) {
    let threads_host =
        ThreadsHost::new("test_mode_and_model_are_chosen_through_config_options", cx).await;
    threads_host.set_known_projects(
        vec![recent_project(
            1,
            &[path!("/project")],
            &[path!("/project")],
            None,
        )],
        cx,
    );
    let agent = ModesAgent::new();
    threads_host.set_agent(agent.clone(), cx);
    let device = threads_host.connect_device(cx).await;

    let (_, _, response) = start_thread_on(&threads_host, &device, cx).await;
    let session_id = response.session_id;
    assert_eq!(
        response.config_options,
        Some(mode_and_model_options("ask", "fast"))
    );

    let response = device
        .request(acp::SetSessionConfigOptionRequest::new(
            session_id.clone(),
            "mode",
            "write",
        ))
        .await
        .expect("the device should change the mode");
    assert_eq!(
        response.config_options,
        mode_and_model_options("write", "fast")
    );
    assert_eq!(*agent.mode.lock(), "write");

    let response = device
        .request(acp::SetSessionConfigOptionRequest::new(
            session_id.clone(),
            "model",
            "smart",
        ))
        .await
        .expect("the device should change the model");
    assert_eq!(
        response.config_options,
        mode_and_model_options("write", "smart")
    );
    assert_eq!(*agent.model.lock(), "smart");
}

/// An agent that reports its own configuration options.
#[derive(Clone)]
struct OptionsAgent {
    stub: StubAgentConnection,
    effort: Arc<parking_lot::Mutex<String>>,
}

impl AgentConnection for OptionsAgent {
    fn agent_id(&self) -> AgentId {
        self.stub.agent_id()
    }

    fn telemetry_id(&self) -> SharedString {
        "options".into()
    }

    fn new_session(
        self: Rc<Self>,
        project: Entity<Project>,
        work_dirs: PathList,
        cx: &mut App,
    ) -> Task<anyhow::Result<Entity<AcpThread>>> {
        Task::ready(Ok(new_thread_on(self, project, work_dirs, cx)))
    }

    fn auth_methods(&self) -> &[acp_v2::AuthMethod] {
        &[]
    }

    fn authenticate(
        &self,
        _method: acp_v2::AuthMethodId,
        _cx: &mut App,
    ) -> Task<anyhow::Result<()>> {
        Task::ready(Ok(()))
    }

    fn prompt(
        &self,
        params: acp_v2::PromptRequest,
        cx: &mut App,
    ) -> Task<anyhow::Result<acp::PromptResponse>> {
        self.stub.prompt(params, cx)
    }

    fn cancel(&self, session_id: &acp_v2::SessionId, cx: &mut App) -> anyhow::Result<()> {
        self.stub.cancel(session_id, cx)
    }

    fn session_config_options(
        &self,
        _session_id: &acp_v2::SessionId,
        _cx: &App,
    ) -> Option<Rc<dyn AgentSessionConfigOptions>> {
        Some(Rc::new(self.clone()))
    }

    fn model_selector(
        &self,
        _session_id: &acp_v2::SessionId,
    ) -> Option<Rc<dyn AgentModelSelector>> {
        Some(self.stub.model_selector_impl())
    }

    fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
        self
    }
}

impl AgentSessionConfigOptions for OptionsAgent {
    fn config_options(&self) -> Vec<acp_v2::SessionConfigOption> {
        vec![
            acp_v2::SessionConfigOption::select(
                "effort",
                "Effort",
                self.effort.lock().clone(),
                vec![
                    acp_v2::SessionConfigSelectOption::new("low", "Low"),
                    acp_v2::SessionConfigSelectOption::new("high", "High"),
                ],
            )
            .category(acp_v2::SessionConfigOptionCategory::ThoughtLevel),
        ]
    }

    fn set_config_option(
        &self,
        config_id: acp_v2::SessionConfigId,
        value: acp_v2::SessionConfigOptionValue,
        _cx: &mut App,
    ) -> Task<anyhow::Result<Vec<acp_v2::SessionConfigOption>>> {
        match (config_id.0.as_ref(), value.as_id()) {
            ("effort", Some(value)) => {
                *self.effort.lock() = value.0.to_string();
                Task::ready(Ok(self.config_options()))
            }
            _ => Task::ready(Err(anyhow::anyhow!("no such option"))),
        }
    }
}

fn effort_option(effort: &str) -> acp::SessionConfigOption {
    acp::SessionConfigOption::select(
        "effort",
        "Effort",
        effort.to_string(),
        vec![
            acp::SessionConfigSelectOption::new("low", "Low"),
            acp::SessionConfigSelectOption::new("high", "High"),
        ],
    )
    .category(acp::SessionConfigOptionCategory::ThoughtLevel)
}

#[gpui::test]
async fn test_agents_own_config_options_pass_through(cx: &mut TestAppContext) {
    let threads_host = ThreadsHost::new("test_agents_own_config_options_pass_through", cx).await;
    threads_host.set_known_projects(
        vec![recent_project(
            1,
            &[path!("/project")],
            &[path!("/project")],
            None,
        )],
        cx,
    );
    let agent = OptionsAgent {
        stub: StubAgentConnection::new(),
        effort: Arc::new(parking_lot::Mutex::new("low".into())),
    };
    threads_host.set_agent(agent.clone(), cx);
    let device = threads_host.connect_device(cx).await;

    let (_, _, response) = start_thread_on(&threads_host, &device, cx).await;
    assert_eq!(
        response.config_options,
        Some(vec![effort_option("low")]),
        "an agent's own options replace the Host's mode and model"
    );

    let changed = device
        .request(acp::SetSessionConfigOptionRequest::new(
            response.session_id.clone(),
            "effort",
            "high",
        ))
        .await
        .expect("the device should change the option");
    assert_eq!(changed.config_options, [effort_option("high")]);
    assert_eq!(*agent.effort.lock(), "high");

    let error = device
        .request(acp::SetSessionConfigOptionRequest::new(
            response.session_id,
            "model",
            "smart",
        ))
        .await
        .expect_err("the agent has no such option");
    assert_eq!(error.code, ErrorCode::INTERNAL_ERROR);
}

fn sibling_request(use_new_worktree: bool) -> SiblingThreadRequest {
    SiblingThreadRequest {
        title: "Write the tests".into(),
        prompt: "Write tests for the greeting".into(),
        agent_id: Some("stub".into()),
        model: None,
        use_new_worktree,
        worktree_name: None,
        base_ref: None,
    }
}

#[gpui::test]
async fn test_zeds_agent_starts_threads_in_a_project_with_no_window(cx: &mut TestAppContext) {
    let threads_host = ThreadsHost::new(
        "test_zeds_agent_starts_threads_in_a_project_with_no_window",
        cx,
    )
    .await;
    cx.update(|cx| {
        HostThreads::global(cx).update(cx, |host_threads, cx| host_threads.set_keep_alive(true, cx))
    });
    threads_host.set_known_projects(
        vec![recent_project(
            1,
            &[path!("/project")],
            &[path!("/project")],
            None,
        )],
        cx,
    );
    let device = threads_host.connect_device(cx).await;
    let (_, thread, _) = start_thread_on(&threads_host, &device, cx).await;
    let project = thread.read_with(cx, |thread, _| thread.project().downgrade());
    let sibling_threads = HostSiblingThreads {
        directory: threads_host
            .host
            .read_with(cx, |host, _| host.threads().downgrade()),
        project,
    };

    let in_worktree = cx
        .update(|cx| {
            let mut async_cx = cx.to_async();
            sibling_threads.create_sibling_thread(sibling_request(true), &mut async_cx)
        })
        .await
        .expect_err("a new git worktree needs a window");
    assert_eq!(in_worktree.to_string(), NEW_WORKTREE_NEEDS_A_WINDOW);
    assert!(cx.windows().is_empty());

    let info = cx
        .update(|cx| {
            let mut async_cx = cx.to_async();
            sibling_threads.create_sibling_thread(sibling_request(false), &mut async_cx)
        })
        .await
        .expect("the Host should start the Thread");
    cx.run_until_parked();
    assert_eq!(info.agent_id, "stub");
    let started = cx
        .update(|cx| {
            ThreadMetadataStore::global(cx)
                .read(cx)
                .entries()
                .find(|metadata| metadata.title.as_deref() == Some("Write the tests"))
                .cloned()
        })
        .expect("the new Thread should be in the threads sidebar's store");
    assert!(!started.is_draft());
    let sibling = threads_host
        .held_thread(started.thread_id, cx)
        .expect("the Host should hold the running Thread");
    sibling.read_with(cx, |sibling, cx| {
        assert_eq!(sibling.status(), acp_thread::ThreadStatus::Generating);
        assert!(
            sibling
                .to_markdown(cx)
                .contains("Write tests for the greeting")
        );
    });
    assert!(cx.windows().is_empty());
}

#[gpui::test]
async fn test_zeds_agent_gets_the_hosts_sibling_threads_once_the_window_closes(
    cx: &mut TestAppContext,
) {
    let threads_host = ThreadsHost::new(
        "test_zeds_agent_gets_the_hosts_sibling_threads_once_the_window_closes",
        cx,
    )
    .await;
    cx.update(|cx| {
        agent::ThreadStore::init_global(cx);
        language_model::LanguageModelRegistry::test(cx);
        agent_ui::test_support::init_host_threads(cx);
        HostThreads::global(cx).update(cx, |host_threads, cx| host_threads.set_keep_alive(true, cx))
    });
    threads_host.set_known_projects(
        vec![recent_project(
            1,
            &[path!("/project")],
            &[path!("/project")],
            None,
        )],
        cx,
    );
    threads_host.host.update(cx, |host, cx| {
        host.threads().update(cx, |threads, _| {
            threads.set_agent_servers(Rc::new(|agent, cx| {
                let fs = AppState::global(cx).fs.clone();
                Ok(agent.server(fs, agent::ThreadStore::global(cx)))
            }));
        });
    });
    let OpenResult {
        window, workspace, ..
    } = cx
        .update(|cx| {
            workspace::open_paths(
                &[PathBuf::from(path!("/project"))],
                threads_host.app_state.clone(),
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .expect("the Project should open");
    drop(workspace);
    let device = threads_host.connect_device(cx).await;
    let response = device
        .request(new_session_request(
            path!("/project"),
            Some(&local_project_id(&[path!("/project")])),
            Some(agent::ZED_AGENT_ID.as_ref()),
        ))
        .await
        .expect("the Host should start a Thread with Zed's agent");
    let thread_id = threads_host
        .host
        .read_with(cx, |host, cx| {
            host.threads().read(cx).thread_id(&response.session_id, cx)
        })
        .expect("the new Thread should have an ID");
    let thread = threads_host
        .held_thread(thread_id, cx)
        .expect("the Host should hold the Thread the device has open");

    cx.update(|cx| window.update(cx, |_, window, _| window.remove_window()))
        .expect("the window should be open");
    cx.run_until_parked();

    let sibling_threads = cx
        .update(|cx| {
            thread
                .read(cx)
                .connection()
                .clone()
                .downcast::<agent::NativeAgentConnection>()
                .and_then(|native| native.0.read(cx).sibling_thread_host())
        })
        .expect("Zed's agent should have someone to start its sibling Threads");
    let in_worktree = cx
        .update(|cx| {
            let mut async_cx = cx.to_async();
            sibling_threads.create_sibling_thread(sibling_request(true), &mut async_cx)
        })
        .await
        .expect_err("a new git worktree needs a window");
    assert_eq!(in_worktree.to_string(), NEW_WORKTREE_NEEDS_A_WINDOW);
}

#[gpui::test]
async fn test_subagent_permission_request_reaches_the_devices_of_its_parent(
    cx: &mut TestAppContext,
) {
    let threads_host = ThreadsHost::new(
        "test_subagent_permission_request_reaches_the_devices_of_its_parent",
        cx,
    )
    .await;
    let device = threads_host.connect_device(cx).await;
    let (thread_id, thread) = load_thread_on(&threads_host, &[&device], cx).await;
    let _turn = start_turn(&thread, cx);
    let subagent = cx.update(|cx| {
        let parent = thread.read(cx);
        let parent_session_id = parent.session_id().clone();
        let connection = parent.connection().clone();
        let project = parent.project().clone();
        let action_log = cx.new(|_| action_log::ActionLog::new(project.clone()));
        let subagent = cx.new(|cx| {
            AcpThread::new(
                Some(parent_session_id),
                Some("Write the tests".into()),
                None,
                connection,
                project,
                action_log,
                acp_v2::SessionId::new("subagent"),
                watch::Receiver::constant(acp_v2::PromptCapabilities::new()),
                cx,
            )
        });
        thread.update(cx, |thread, cx| {
            thread.register_subagent(subagent.clone(), cx)
        });
        subagent
    });
    cx.run_until_parked();

    let (_, outcome) = request_authorization(&subagent, external_agent_options(), cx);

    let mut prompts = device.take_permission_prompts();
    assert_eq!(prompts.len(), 1, "the device should be asked");
    let prompt = prompts.remove(0);
    assert_eq!(
        prompt.0.session_id,
        session_id_of(thread_id),
        "the request should come as part of the parent's session"
    );
    assert_eq!(
        prompt
            .0
            .meta
            .as_ref()
            .and_then(|meta| meta.get("zed"))
            .map(|zed| zed["subagent"].clone()),
        Some(json!({ "title": "Write the tests" }))
    );
    answer(prompt, "allow-once");
    cx.run_until_parked();
    assert_eq!(
        selected_option(outcome.await),
        Some((
            "allow-once".to_string(),
            acp_v2::PermissionOptionKind::AllowOnce
        )),
        "the device's answer should reach the subagent"
    );
}

#[gpui::test]
async fn test_patches_and_plans_reach_the_device(cx: &mut TestAppContext) {
    let threads_host = ThreadsHost::new("test_patches_and_plans_reach_the_device", cx).await;
    let device = threads_host.connect_device(cx).await;
    let (thread_id, thread) = load_thread_on(&threads_host, &[&device], cx).await;
    let diff: acp_v2::Diff = serde_json::from_value(json!({
        "changes": [{ "operation": "modify", "path": "/project/file.txt" }],
        "patch": {
            "format": "git_patch",
            "text": "--- /project/file.txt\n+++ /project/file.txt\n@@ -1 +1 @@\n-Hello\n+Hi\n"
        }
    }))
    .expect("a valid v2 diff");

    thread.update(cx, |thread, cx| {
        thread
            .upsert_wire_tool_call(
                acp_v2::ToolCallUpdate::new("patch-1")
                    .title("Edit file.txt")
                    .content(vec![acp_v2::ToolCallContent::Diff(Box::new(diff))]),
                cx,
            )
            .expect("the tool call should be added");
        thread
            .update_plan(
                acp::Plan::new(vec![acp::PlanEntry::new(
                    "Greet politely",
                    acp::PlanEntryPriority::High,
                    acp::PlanEntryStatus::InProgress,
                )]),
                cx,
            )
            .expect("the plan should be set");
    });
    cx.run_until_parked();

    let updates = device.take_session_updates(&session_id_of(thread_id));
    let tool_call = updates
        .iter()
        .find_map(|update| match update {
            acp::SessionUpdate::ToolCall(call) if call.tool_call_id.0.as_ref() == "patch-1" => {
                Some(call.clone())
            }
            _ => None,
        })
        .expect("the device should get the tool call");
    assert_eq!(
        tool_call.content,
        [acp::ToolCallContent::Diff(
            acp::Diff::new("/project/file.txt", "Hi\n").old_text("Hello\n".to_string())
        )]
    );
    assert!(
        updates.contains(&acp::SessionUpdate::Plan(acp::Plan::new(vec![
            acp::PlanEntry::new(
                "Greet politely",
                acp::PlanEntryPriority::High,
                acp::PlanEntryStatus::InProgress,
            )
        ]))),
        "the device should get the plan: {updates:?}"
    );
}
