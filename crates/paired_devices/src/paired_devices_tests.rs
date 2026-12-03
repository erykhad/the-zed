//! Seam tests: what a Paired Device can reach on the Host. Each test plays
//! the phone, pairing through the Host and talking ACP over an in-memory
//! channel.

use agent_client_protocol::{Agent, Channel, Client, schema::ProtocolVersion, v1::schema as acp};
use futures::channel::oneshot;
use gpui::{AppContext as _, Entity, Task, TestAppContext};
use settings::SettingsStore;
use std::{
    net::Ipv4Addr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crate::{
    ConnectionRejected, Event, FakeTailscale, Host, PAIRING_CODE_LIFETIME, PAIRING_PAYLOAD_VERSION,
    PairedDevicesDb, PairingError, PairingRequest, PairingResponse, PairingSession, PairingState,
    TailnetIdentity, TailscaleStatus,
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

/// The phone's end of a device connection.
struct TestDevice {
    connection: agent_client_protocol::v1::ConnectionTo<Agent>,
    closed: Arc<AtomicBool>,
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
        let (connection_tx, connection_rx) = oneshot::channel();
        let task = cx.background_spawn({
            let closed = closed.clone();
            Client
                .v1()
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
            _task: task,
        })
    }

    async fn initialize(&self) -> Result<acp::InitializeResponse, agent_client_protocol::Error> {
        self.connection
            .send_request(acp::InitializeRequest::new(ProtocolVersion::V1))
            .block_task()
            .await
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
