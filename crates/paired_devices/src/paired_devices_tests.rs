//! Seam tests: what a Paired Device can reach on the Host. Each test plays
//! the phone, pairing through the Host and talking ACP over an in-memory
//! channel.

use acp_thread::{AcpThread, AgentConnection, StubAgentConnection};
use agent_client_protocol::{
    Agent, Channel, Client, JsonRpcRequest, schema::ProtocolVersion, v1::schema as acp,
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
use futures::channel::oneshot;
use gpui::{App, AppContext as _, Entity, SharedString, Task, TestAppContext};
use project::{AgentId, Project, WorktreePaths};
use remote::{RemoteConnectionOptions, SshConnectionOptions};
use remote_connection::InteractiveAuthRequired;
use serde_json::json;
use settings::SettingsStore;
use std::{
    any::Any,
    net::Ipv4Addr,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use util::{path, path_list::PathList};
use workspace::AppState;

use crate::{
    ChangedFile, ChangedFilesRequest, ConnectionRejected, Event, FakeTailscale, Host,
    PAIRING_CODE_LIFETIME, PAIRING_PAYLOAD_VERSION, PairedDevicesDb, PairingError, PairingRequest,
    PairingResponse, PairingSession, PairingState, REMOTE_PROJECT_UNAVAILABLE, TailnetIdentity,
    TailscaleStatus, ThreadStatus, ThreadStatusNotification,
};

fn identity() -> TailnetIdentity {
    TailnetIdentity {
        host_name: "studio".into(),
        ipv4: Ipv4Addr::new(100, 101, 102, 103),
        magic_dns_name: Some("studio.tail1234.ts.net".into()),
    }
}

async fn new_host(
    db_name: &'static str,
    cx: &mut TestAppContext,
) -> (Entity<Host>, Arc<FakeTailscale>, PairedDevicesDb) {
    cx.update(|cx| {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);
    });
    let tailscale = FakeTailscale::new(TailscaleStatus::Running(identity()));
    let db = PairedDevicesDb::open_test_db(db_name).await;
    let host = cx.new(|cx| Host::new_without_listener(tailscale.clone(), db.clone(), cx));
    (host, tailscale, db)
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
}

/// The phone's end of a device connection.
struct TestDevice {
    connection: agent_client_protocol::v1::ConnectionTo<Agent>,
    closed: Arc<AtomicBool>,
    notifications: Arc<parking_lot::Mutex<Vec<DeviceNotification>>>,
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
    let (host, _tailscale, _db) = new_host(
        "test_revoke_closes_open_connections_and_rejects_later_ones",
        cx,
    )
    .await;
    let (_session, payload) = start_pairing(&host, cx);
    let pairing_code = payload["pairing_code"].as_str().unwrap_or_default();
    let response = pair(&host, pairing_code, cx)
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
    let tailscale = FakeTailscale::new(TailscaleStatus::Running(TailnetIdentity {
        host_name: "loopback".into(),
        ipv4: Ipv4Addr::LOCALHOST,
        magic_dns_name: None,
    }));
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
        let tailscale = FakeTailscale::new(TailscaleStatus::Running(identity()));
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
                "project": { "paths": [path!("/project")], "remote": null },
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
                "project": { "paths": [path!("/other")], "remote": null },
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
    assert!(threads_host.held_thread(thread_id, cx).is_none());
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
