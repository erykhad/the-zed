use agent_client_protocol::ConnectTo;
use anyhow::{Result, anyhow};
use futures::{
    StreamExt as _,
    channel::{mpsc, oneshot},
};
use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, Global, SharedString, Subscription, Task,
    WeakEntity,
};
use settings::{Settings as _, SettingsStore};
use std::{fmt, net::SocketAddr, sync::Arc, time::Duration};
use time::OffsetDateTime;
use util::ResultExt as _;
use uuid::Uuid;

use crate::{
    PairedDevicesSettings, acp_endpoint,
    device_sessions::DeviceSessions,
    listener,
    pairing::{
        DeviceToken, PAIRING_PAYLOAD_VERSION, PairingError, PairingPayload, PairingRequest,
        PairingResponse, PairingSession, PairingState, TokenHash, generate_pairing_code,
        validate_pairing_request,
    },
    persistence::{PairedDevicesDb, StoredDevice},
    tailscale::{Tailscale, TailscaleStatus},
    threads::ThreadDirectory,
};

/// How often the Host checks Tailscale while it listens, so that it follows
/// Tailscale stopping, starting or changing address.
const TAILSCALE_POLL_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DeviceId(Uuid);

impl DeviceId {
    pub(crate) fn new() -> Self {
        Self(Uuid::new_v4())
    }

    pub(crate) fn from_uuid(uuid: Uuid) -> Self {
        Self(uuid)
    }

    pub(crate) fn as_uuid(&self) -> Uuid {
        self.0
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PairedDevice {
    pub id: DeviceId,
    pub name: SharedString,
    pub paired_at: OffsetDateTime,
    pub last_seen_at: Option<OffsetDateTime>,
    pub tailscale_device_id: Option<String>,
    pub push_token: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionRejected {
    MissingToken,
    InvalidToken,
}

impl fmt::Display for ConnectionRejected {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConnectionRejected::MissingToken => {
                write!(formatter, "The connection has no device token.")
            }
            ConnectionRejected::InvalidToken => write!(
                formatter,
                "The device token is invalid. The device may have been revoked; pair it again."
            ),
        }
    }
}

impl std::error::Error for ConnectionRejected {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ListenerState {
    /// Nothing needs the listener: there are no Paired Devices and no Pair a
    /// Device dialog is open, or Tailscale isn't ready.
    Off,
    Starting(SocketAddr),
    Listening(SocketAddr),
    Failed {
        address: SocketAddr,
        error: SharedString,
    },
}

#[derive(Clone, Debug)]
pub enum Event {
    /// A device was paired or revoked.
    PairedDevicesChanged,
}

struct DeviceConnection {
    id: usize,
    device_id: DeviceId,
    _task: Task<()>,
}

struct GlobalHost(Entity<Host>);

impl Global for GlobalHost {}

/// The Zed side of Paired Devices: the device registry, Pairing, the
/// listener on the tailnet address, and every open device connection.
pub struct Host {
    tailscale: Arc<dyn Tailscale>,
    db: PairedDevicesDb,
    threads: Entity<ThreadDirectory>,
    devices: Vec<StoredDevice>,
    connections: Vec<DeviceConnection>,
    next_connection_id: usize,
    pairing_sessions: Vec<WeakEntity<PairingSession>>,
    tailscale_status: Option<Result<TailscaleStatus, SharedString>>,
    tailscale_check: Option<Task<()>>,
    listener_enabled: bool,
    listener_state: ListenerState,
    /// The address the listener was asked to bind, which differs from the
    /// bound one when the port setting is 0, and the task running it.
    listener: Option<(SocketAddr, Task<()>)>,
    poll_task: Option<Task<()>>,
    port: u16,
    _settings_subscription: Subscription,
}

impl EventEmitter<Event> for Host {}

impl Host {
    pub fn new(tailscale: Arc<dyn Tailscale>, db: PairedDevicesDb, cx: &mut Context<Self>) -> Self {
        let threads = cx.new(ThreadDirectory::new);
        Self::build(tailscale, db, threads, true, cx)
    }

    /// A Host that never opens a socket. Tests connect devices to it over
    /// in-memory channels.
    #[cfg(any(test, feature = "test-support"))]
    pub fn new_without_listener(
        tailscale: Arc<dyn Tailscale>,
        db: PairedDevicesDb,
        cx: &mut Context<Self>,
    ) -> Self {
        let threads = cx.new(ThreadDirectory::new);
        Self::build(tailscale, db, threads, false, cx)
    }

    #[cfg(test)]
    pub(crate) fn threads(&self) -> &Entity<ThreadDirectory> {
        &self.threads
    }

    fn build(
        tailscale: Arc<dyn Tailscale>,
        db: PairedDevicesDb,
        threads: Entity<ThreadDirectory>,
        listener_enabled: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let devices = db.list_devices().log_err().unwrap_or_default();
        let settings_subscription = cx.observe_global::<SettingsStore>(|this, cx| {
            let port = PairedDevicesSettings::get_global(cx).port;
            if port != this.port {
                this.port = port;
                this.update_listener(cx);
            }
        });
        let mut this = Self {
            tailscale,
            db,
            threads,
            devices,
            connections: Vec::new(),
            next_connection_id: 0,
            pairing_sessions: Vec::new(),
            tailscale_status: None,
            tailscale_check: None,
            listener_enabled,
            listener_state: ListenerState::Off,
            listener: None,
            poll_task: None,
            port: PairedDevicesSettings::get_global(cx).port,
            _settings_subscription: settings_subscription,
        };
        this.update_listener(cx);
        this
    }

    pub fn global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalHost>().map(|global| global.0.clone())
    }

    pub(crate) fn set_global(host: Entity<Self>, cx: &mut App) {
        cx.set_global(GlobalHost(host));
    }

    pub fn paired_devices(&self) -> impl Iterator<Item = &PairedDevice> {
        self.devices.iter().map(|stored| &stored.device)
    }

    pub fn has_paired_devices(&self) -> bool {
        !self.devices.is_empty()
    }

    pub fn is_connected(&self, device_id: DeviceId) -> bool {
        self.connections
            .iter()
            .any(|connection| connection.device_id == device_id)
    }

    /// `None` until the first check finishes.
    pub fn tailscale_status(&self) -> Option<&Result<TailscaleStatus, SharedString>> {
        self.tailscale_status.as_ref()
    }

    pub fn is_checking_tailscale(&self) -> bool {
        self.tailscale_check.is_some()
    }

    pub fn listener_state(&self) -> &ListenerState {
        &self.listener_state
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Why Pairing can't work right now, or `None` when it can.
    pub fn pairing_blocker(&self) -> Option<SharedString> {
        match &self.tailscale_status {
            None => Some("Checking Tailscale on this computer…".into()),
            Some(Err(error)) => Some(format!("Couldn't read Tailscale's status: {error}").into()),
            Some(Ok(TailscaleStatus::NotInstalled)) => Some(
                "Tailscale isn't installed on this computer. Install it from tailscale.com and sign in to your tailnet."
                    .into(),
            ),
            Some(Ok(TailscaleStatus::NotRunning)) => Some(
                "Tailscale isn't running on this computer. Start Tailscale and connect to your tailnet."
                    .into(),
            ),
            Some(Ok(TailscaleStatus::NeedsLogin)) => Some(
                "Tailscale isn't signed in on this computer. Sign in to your tailnet.".into(),
            ),
            Some(Ok(TailscaleStatus::Running(_))) => match &self.listener_state {
                ListenerState::Failed { address, error } => {
                    Some(format!("Zed couldn't listen on {address}: {error}").into())
                }
                _ => None,
            },
        }
    }

    pub fn refresh_tailscale_status(&mut self, cx: &mut Context<Self>) {
        if self.tailscale_check.is_some() {
            return;
        }
        let status = self.tailscale.status(cx);
        self.tailscale_check = Some(cx.spawn(async move |this, cx| {
            let status = status.await;
            this.update(cx, |this, cx| {
                this.tailscale_check = None;
                let status = status.map_err(|error| SharedString::from(format!("{error:#}")));
                if this.tailscale_status.as_ref() != Some(&status) {
                    this.tailscale_status = Some(status);
                    // A changed status may mean a changed address, so bind again.
                    this.restart_listener(cx);
                } else if matches!(this.listener_state, ListenerState::Failed { .. }) {
                    this.restart_listener(cx);
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Opens a Pairing window. Its code works until the returned session is
    /// released, which the Pair a Device dialog does when it closes.
    pub fn start_pairing(&mut self, cx: &mut Context<Self>) -> Result<Entity<PairingSession>> {
        let code = generate_pairing_code()?;
        let session = cx.new(|cx| PairingSession::new(code, cx));
        self.pairing_sessions
            .retain(|session| session.upgrade().is_some());
        self.pairing_sessions.push(session.downgrade());
        cx.observe_release(&session, |this, _, cx| {
            this.pairing_sessions
                .retain(|session| session.upgrade().is_some());
            this.update_listener(cx);
        })
        .detach();
        self.refresh_tailscale_status(cx);
        self.update_listener(cx);
        Ok(session)
    }

    /// What the session's QR code should hold, or why Pairing can't work.
    pub fn pairing_payload(
        &self,
        session: &Entity<PairingSession>,
        cx: &App,
    ) -> Result<PairingPayload, SharedString> {
        if let Some(blocker) = self.pairing_blocker() {
            return Err(blocker);
        }
        let Some(Ok(TailscaleStatus::Running(identity))) = &self.tailscale_status else {
            return Err("Tailscale isn't ready.".into());
        };
        let port = match self.listener_state {
            ListenerState::Listening(address) => address.port(),
            _ => self.port,
        };
        Ok(PairingPayload {
            version: PAIRING_PAYLOAD_VERSION,
            host_name: identity.host_name.clone(),
            tailnet_ipv4: identity.ipv4,
            magic_dns_name: identity.magic_dns_name.clone(),
            port,
            pairing_code: session.read(cx).code().to_string(),
        })
    }

    /// Handles a Pairing request: exchanges a pairing code for a device token.
    pub fn pair(
        &mut self,
        request: PairingRequest,
        cx: &mut Context<Self>,
    ) -> Task<Result<PairingResponse, PairingError>> {
        let (pairing_code, device_name, push_token) = match validate_pairing_request(request) {
            Ok(request) => request,
            Err(error) => return Task::ready(Err(error)),
        };

        let now = cx.background_executor().now();
        let Some(session) = self
            .pairing_sessions
            .iter()
            .filter_map(|session| session.upgrade())
            .find(|session| session.read(cx).accepts(&pairing_code, now))
        else {
            return Task::ready(Err(PairingError::InvalidCode));
        };
        // Codes are single-use, whatever happens next.
        session.update(cx, |session, cx| {
            session.set_state(PairingState::Pairing, cx)
        });

        let token = match DeviceToken::generate() {
            Ok(token) => token,
            Err(error) => {
                session.update(cx, |session, cx| {
                    session.set_state(PairingState::Failed(format!("{error:#}").into()), cx)
                });
                return Task::ready(Err(PairingError::Internal(error)));
            }
        };
        let stored = StoredDevice {
            device: PairedDevice {
                id: DeviceId::new(),
                name: device_name,
                paired_at: now_utc_seconds(),
                last_seen_at: None,
                tailscale_device_id: None,
                push_token,
            },
            token_hash: token.hash(),
        };

        let db = self.db.clone();
        cx.spawn(async move |this, cx| {
            let saved = db.insert(stored.clone()).await;
            this.update(cx, |this, cx| match saved {
                Ok(()) => {
                    let device = stored.device.clone();
                    this.devices.push(stored);
                    session.update(cx, |session, cx| {
                        session.set_state(PairingState::Paired(device.clone()), cx)
                    });
                    cx.emit(Event::PairedDevicesChanged);
                    cx.notify();
                    this.update_listener(cx);
                    Ok(PairingResponse {
                        device_id: device.id.to_string(),
                        device_token: token.into_string(),
                    })
                }
                Err(error) => {
                    session.update(cx, |session, cx| {
                        session.set_state(PairingState::Failed(format!("{error:#}").into()), cx)
                    });
                    Err(PairingError::Internal(error))
                }
            })
            .map_err(PairingError::Internal)?
        })
    }

    /// Checks the `Authorization` header of a device connection.
    pub fn authenticate(
        &self,
        authorization: Option<&str>,
    ) -> Result<DeviceId, ConnectionRejected> {
        let token = authorization
            .and_then(bearer_token)
            .ok_or(ConnectionRejected::MissingToken)?;
        let token_hash = TokenHash::of(token);
        self.devices
            .iter()
            .find(|stored| stored.token_hash == token_hash)
            .map(|stored| stored.device.id)
            .ok_or(ConnectionRejected::InvalidToken)
    }

    /// Serves ACP to an authenticated device over `transport` until either
    /// side closes it or the device is revoked.
    pub fn connect(
        &mut self,
        authorization: Option<&str>,
        transport: impl ConnectTo<agent_client_protocol::Agent> + 'static,
        cx: &mut Context<Self>,
    ) -> Result<DeviceId, ConnectionRejected> {
        let device_id = self.authenticate(authorization)?;

        // Each Paired Device has one connection. A phone that slept may have
        // left its previous one half-open, so a new connection replaces it.
        self.connections
            .retain(|connection| connection.device_id != device_id);

        let connection_id = self.next_connection_id;
        self.next_connection_id += 1;
        let (requests_tx, mut requests_rx) = mpsc::unbounded();
        let (connection_tx, connection_rx) = oneshot::channel();
        let io_task = cx.background_spawn(acp_endpoint::serve(
            transport,
            acp_endpoint::host_info(self.host_name(), cx),
            requests_tx,
            connection_tx,
        ));
        let threads = self.threads.clone();
        let task = cx.spawn(async move |this, cx| {
            let serve = async {
                if let Err(error) = io_task.await {
                    log::info!("Paired Device connection ended: {error}");
                }
            };
            let dispatch = async {
                let Ok(connection) = connection_rx.await else {
                    return;
                };
                // Dropping the sessions when the connection ends releases the Threads the
                // device had open.
                let sessions = cx.new(|cx| DeviceSessions::new(connection, threads, cx));
                while let Some(request) = requests_rx.next().await {
                    sessions.update(cx, |sessions, cx| sessions.handle_request(request, cx));
                }
            };
            futures::join!(serve, dispatch);
            this.update(cx, |this, cx| this.connection_closed(connection_id, cx))
                .ok();
        });
        self.connections.push(DeviceConnection {
            id: connection_id,
            device_id,
            _task: task,
        });
        self.mark_seen(device_id, cx);
        Ok(device_id)
    }

    /// Removes a Paired Device and closes its open connections at once.
    pub fn revoke(&mut self, device_id: DeviceId, cx: &mut Context<Self>) -> Task<Result<()>> {
        let removed = self
            .devices
            .iter()
            .any(|stored| stored.device.id == device_id);
        if !removed {
            return Task::ready(Err(anyhow!("there's no Paired Device with ID {device_id}")));
        }
        self.devices.retain(|stored| stored.device.id != device_id);
        self.connections
            .retain(|connection| connection.device_id != device_id);
        cx.emit(Event::PairedDevicesChanged);
        cx.notify();
        self.update_listener(cx);

        let db = self.db.clone();
        cx.background_spawn(async move { db.delete_device(device_id.as_uuid()).await })
    }

    fn connection_closed(&mut self, connection_id: usize, cx: &mut Context<Self>) {
        let Some(index) = self
            .connections
            .iter()
            .position(|connection| connection.id == connection_id)
        else {
            return;
        };
        let connection = self.connections.remove(index);
        self.mark_seen(connection.device_id, cx);
    }

    fn mark_seen(&mut self, device_id: DeviceId, cx: &mut Context<Self>) {
        let Some(stored) = self
            .devices
            .iter_mut()
            .find(|stored| stored.device.id == device_id)
        else {
            return;
        };
        let now = now_utc_seconds();
        stored.device.last_seen_at = Some(now);
        let db = self.db.clone();
        db::write_and_log(cx, move || async move {
            db.set_last_seen(now.unix_timestamp(), device_id.as_uuid())
                .await
        });
        cx.notify();
    }

    fn host_name(&self) -> Option<String> {
        match &self.tailscale_status {
            Some(Ok(TailscaleStatus::Running(identity))) => Some(identity.host_name.clone()),
            _ => None,
        }
    }

    fn listener_wanted(&self) -> bool {
        // Listening only while something needs it keeps Zed off the network,
        // and away from firewall prompts, for people who never pair a device.
        self.listener_enabled
            && (self.has_paired_devices()
                || self
                    .pairing_sessions
                    .iter()
                    .any(|session| session.upgrade().is_some()))
    }

    fn listen_address(&self) -> Option<SocketAddr> {
        match &self.tailscale_status {
            Some(Ok(TailscaleStatus::Running(identity))) => {
                Some(SocketAddr::from((identity.ipv4, self.port)))
            }
            _ => None,
        }
    }

    fn update_listener(&mut self, cx: &mut Context<Self>) {
        if !self.listener_wanted() {
            self.poll_task = None;
            self.stop_listener(cx);
            return;
        }

        if self.poll_task.is_none() {
            self.poll_task = Some(cx.spawn(async move |this, cx| {
                loop {
                    let polled = this.update(cx, |this, cx| this.refresh_tailscale_status(cx));
                    if polled.is_err() {
                        break;
                    }
                    cx.background_executor()
                        .timer(TAILSCALE_POLL_INTERVAL)
                        .await;
                }
            }));
        }

        let requested_address = self.listener.as_ref().map(|(address, _)| *address);
        if self.listen_address() != requested_address {
            self.restart_listener(cx);
        }
    }

    fn restart_listener(&mut self, cx: &mut Context<Self>) {
        self.stop_listener(cx);
        if !self.listener_wanted() {
            return;
        }
        if let Some(address) = self.listen_address() {
            self.listener_state = ListenerState::Starting(address);
            self.listener = Some((address, listener::listen(address, cx)));
            cx.notify();
        }
    }

    fn stop_listener(&mut self, cx: &mut Context<Self>) {
        self.listener = None;
        if self.listener_state != ListenerState::Off {
            self.listener_state = ListenerState::Off;
            cx.notify();
        }
    }

    pub(crate) fn listener_started(&mut self, address: SocketAddr, cx: &mut Context<Self>) {
        self.listener_state = ListenerState::Listening(address);
        cx.notify();
    }

    pub(crate) fn listener_failed(
        &mut self,
        address: SocketAddr,
        error: String,
        cx: &mut Context<Self>,
    ) {
        log::warn!("Paired Devices listener on {address} failed: {error}");
        self.listener_state = ListenerState::Failed {
            address,
            error: error.into(),
        };
        cx.notify();
    }
}

fn bearer_token(authorization: &str) -> Option<&str> {
    let (scheme, token) = authorization.trim().split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

/// The registry stores whole seconds, so in-memory records do too.
fn now_utc_seconds() -> OffsetDateTime {
    let now = OffsetDateTime::now_utc();
    now.replace_nanosecond(0).unwrap_or(now)
}
