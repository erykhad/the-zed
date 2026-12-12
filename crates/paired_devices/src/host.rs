use agent_client_protocol::ConnectTo;
use anyhow::{Context as _, Result, anyhow, bail};
use futures::{
    FutureExt as _, StreamExt as _,
    channel::{mpsc, oneshot},
    future::Shared,
};
use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, Global, SharedString, Subscription, Task,
    WeakEntity,
};
use settings::{Settings as _, SettingsStore};
use std::{
    fmt,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use time::OffsetDateTime;
use util::ResultExt as _;
use uuid::Uuid;

use crate::{
    PairedDevicesSettings, acp_endpoint,
    device_sessions::DeviceSessions,
    listener,
    pairing::{
        AuthKeyState, DeviceToken, PAIRING_PAYLOAD_VERSION, PairingError, PairingPayload,
        PairingRequest, PairingResponse, PairingSession, PairingState, TokenHash,
        ValidPairingRequest, generate_pairing_code, validate_pairing_request,
    },
    persistence::{PairedDevicesDb, StoredDevice},
    tailscale::{Tailscale, TailscaleStatus},
    tailscale_admin::{AuthKey, OAuthClient, PAIRED_DEVICE_TAG},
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

/// Whether Zed can manage the tailnet with the user's OAuth client: create a
/// key for each Pairing and remove revoked phones.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TailscaleSetup {
    /// Zed is reading the OAuth client from the credential store.
    Loading,
    NotSetUp,
    SetUp {
        client_id: String,
    },
    /// The credential store couldn't be read.
    Unreadable(SharedString),
}

type OAuthClientTask = Shared<Task<Result<Option<OAuthClient>, SharedString>>>;

enum OAuthClientState {
    NotLoaded,
    Loading(OAuthClientTask),
    Loaded(Option<OAuthClient>),
    Unreadable(SharedString),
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
    oauth_client: OAuthClientState,
    checking_oauth_client: bool,
    oauth_client_error: Option<SharedString>,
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
            oauth_client: OAuthClientState::NotLoaded,
            checking_oauth_client: false,
            oauth_client_error: None,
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

    pub fn has_connected_devices(&self) -> bool {
        !self.connections.is_empty()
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
                _ => match self.tailscale_setup() {
                    TailscaleSetup::SetUp { .. } => None,
                    TailscaleSetup::Loading => {
                        Some("Reading Zed's Tailscale OAuth client…".into())
                    }
                    TailscaleSetup::NotSetUp => Some(
                        "Finish the Tailscale setup on the Paired Devices settings page first. Zed needs it to add the phone to your tailnet."
                            .into(),
                    ),
                    TailscaleSetup::Unreadable(error) => Some(
                        format!("Couldn't read Zed's Tailscale OAuth client: {error}").into(),
                    ),
                },
            },
        }
    }

    pub fn tailscale_setup(&self) -> TailscaleSetup {
        match &self.oauth_client {
            OAuthClientState::NotLoaded | OAuthClientState::Loading(_) => TailscaleSetup::Loading,
            OAuthClientState::Loaded(None) => TailscaleSetup::NotSetUp,
            OAuthClientState::Loaded(Some(client)) => TailscaleSetup::SetUp {
                client_id: client.client_id.clone(),
            },
            OAuthClientState::Unreadable(error) => TailscaleSetup::Unreadable(error.clone()),
        }
    }

    /// Reads the OAuth client from the credential store, unless it's read.
    pub fn load_tailscale_setup(&mut self, cx: &mut Context<Self>) {
        // The load runs without being awaited and records its result itself.
        drop(self.oauth_client(cx));
    }

    pub fn is_checking_oauth_client(&self) -> bool {
        self.checking_oauth_client
    }

    /// Why the last OAuth client the user entered was refused.
    pub fn oauth_client_error(&self) -> Option<&SharedString> {
        self.oauth_client_error.as_ref()
    }

    /// Checks an OAuth client by creating an auth key and deleting it, then
    /// keeps it in the credential store. A refused client isn't kept, and
    /// [`Self::oauth_client_error`] says why.
    pub fn set_up_tailscale(
        &mut self,
        client_id: &str,
        client_secret: &str,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let client = OAuthClient {
            client_id: client_id.trim().to_string(),
            client_secret: client_secret.trim().to_string(),
        };
        if client.client_id.is_empty() || client.client_secret.is_empty() {
            let error = SharedString::from("Enter both the OAuth client's ID and its secret.");
            self.oauth_client_error = Some(error.clone());
            cx.notify();
            return Task::ready(Err(anyhow!(error)));
        }

        self.checking_oauth_client = true;
        self.oauth_client_error = None;
        cx.notify();
        let tailscale = self.tailscale.clone();
        cx.spawn(async move |this, cx| {
            let checked = async {
                let key = cx
                    .update(|cx| tailscale.create_auth_key(&client, cx))
                    .await?;
                cx.update(|cx| tailscale.delete_auth_key(&client, &key.id, cx))
                    .await
                    .context("deleting the auth key Zed created to check the client")?;
                client
                    .store(cx)
                    .await
                    .context("saving the client in the credential store")?;
                anyhow::Ok(())
            }
            .await;
            this.update(cx, |this, cx| {
                this.checking_oauth_client = false;
                match &checked {
                    Ok(()) => {
                        this.oauth_client = OAuthClientState::Loaded(Some(client));
                        this.request_missing_auth_keys(cx);
                    }
                    Err(error) => {
                        this.oauth_client_error = Some(format!("{error:#}").into());
                    }
                }
                cx.notify();
            })?;
            checked
        })
    }

    /// Forgets the OAuth client. Pairing needs the setup again afterwards.
    pub fn remove_tailscale_setup(&mut self, cx: &mut Context<Self>) -> Task<Result<()>> {
        cx.spawn(async move |this, cx| {
            OAuthClient::forget(cx)
                .await
                .context("removing the OAuth client from the credential store")?;
            this.update(cx, |this, cx| {
                this.oauth_client = OAuthClientState::Loaded(None);
                this.oauth_client_error = None;
                cx.notify();
            })
        })
    }

    fn oauth_client(&mut self, cx: &mut Context<Self>) -> OAuthClientTask {
        match &self.oauth_client {
            OAuthClientState::Loaded(client) => {
                return Task::ready(Ok(client.clone())).shared();
            }
            OAuthClientState::Loading(task) => return task.clone(),
            // A failed read is tried again, in case the store was locked.
            OAuthClientState::NotLoaded | OAuthClientState::Unreadable(_) => {}
        }
        let task = cx
            .spawn(async move |this, cx| {
                let loaded = OAuthClient::load(cx)
                    .await
                    .map_err(|error| SharedString::from(format!("{error:#}")));
                this.update(cx, |this, cx| {
                    if matches!(this.oauth_client, OAuthClientState::Loading(_)) {
                        this.oauth_client = match &loaded {
                            Ok(client) => OAuthClientState::Loaded(client.clone()),
                            Err(error) => OAuthClientState::Unreadable(error.clone()),
                        };
                        cx.notify();
                    }
                })
                .ok();
                loaded
            })
            .shared();
        self.oauth_client = OAuthClientState::Loading(task.clone());
        cx.notify();
        task
    }

    /// Creates a fresh auth key for a Pairing session, replacing and
    /// deleting the one it had.
    fn request_auth_key(&mut self, session: &Entity<PairingSession>, cx: &mut Context<Self>) {
        let (request, replaced) = session.update(cx, |session, cx| session.request_auth_key(cx));
        if let Some(replaced) = replaced {
            self.delete_auth_key(replaced, cx);
        }
        let client = self.oauth_client(cx);
        let tailscale = self.tailscale.clone();
        let session = session.downgrade();
        cx.spawn(async move |this, cx| {
            let auth_key = match client.await {
                Ok(Some(client)) => {
                    match cx.update(|cx| tailscale.create_auth_key(&client, cx)).await {
                        Ok(key) => AuthKeyState::Ready(key),
                        Err(error) => AuthKeyState::Failed(format!("{error:#}").into()),
                    }
                }
                Ok(None) => AuthKeyState::NotSetUp,
                Err(error) => AuthKeyState::Failed(error),
            };
            let accepted = session
                .update(cx, |session, cx| {
                    session.finish_auth_key_request(request, auth_key.clone(), cx)
                })
                .unwrap_or(false);
            // The dialog closed, or asked for another key, while this one was
            // being created, so nothing will ever use it.
            if !accepted && let AuthKeyState::Ready(key) = auth_key {
                this.update(cx, |this, cx| this.delete_auth_key(key, cx))
                    .ok();
            }
        })
        .detach();
    }

    fn request_missing_auth_keys(&mut self, cx: &mut Context<Self>) {
        let sessions = self
            .pairing_sessions
            .iter()
            .filter_map(|session| session.upgrade())
            .filter(|session| *session.read(cx).auth_key() == AuthKeyState::NotSetUp)
            .collect::<Vec<_>>();
        for session in sessions {
            self.request_auth_key(&session, cx);
        }
    }

    fn delete_auth_key(&mut self, key: AuthKey, cx: &mut Context<Self>) {
        let client = self.oauth_client(cx);
        let tailscale = self.tailscale.clone();
        cx.spawn(async move |_, cx| {
            let client = match client.await {
                Ok(Some(client)) => client,
                Ok(None) => {
                    log::warn!(
                        "Couldn't delete Tailscale auth key {}: there's no OAuth client anymore",
                        key.id
                    );
                    return;
                }
                Err(error) => {
                    log::warn!("Couldn't delete Tailscale auth key {}: {error}", key.id);
                    return;
                }
            };
            cx.update(|cx| tailscale.delete_auth_key(&client, &key.id, cx))
                .await
                .with_context(|| format!("deleting Tailscale auth key {}", key.id))
                .log_err();
        })
        .detach();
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
        cx.observe_release(&session, |this, session, cx| {
            // The key goes when the dialog closes, whether or not a phone used it.
            if let Some(key) = session.take_auth_key() {
                this.delete_auth_key(key, cx);
            }
            this.pairing_sessions
                .retain(|session| session.upgrade().is_some());
            this.update_listener(cx);
        })
        .detach();
        self.request_auth_key(&session, cx);
        self.refresh_tailscale_status(cx);
        self.update_listener(cx);
        Ok(session)
    }

    /// Gives an expired or failed session a new pairing code and auth key.
    pub fn renew_pairing(
        &mut self,
        session: &Entity<PairingSession>,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        session.update(cx, |session, cx| session.renew(cx))?;
        self.request_auth_key(session, cx);
        Ok(())
    }

    /// Asks again for an auth key that couldn't be created.
    pub fn retry_auth_key(&mut self, session: &Entity<PairingSession>, cx: &mut Context<Self>) {
        if matches!(
            session.read(cx).auth_key(),
            AuthKeyState::Failed(_) | AuthKeyState::NotSetUp
        ) {
            self.request_auth_key(session, cx);
        }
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
        let tailscale_auth_key = match session.read(cx).auth_key() {
            AuthKeyState::Ready(key) => key.key.clone(),
            AuthKeyState::Creating => {
                return Err("Creating a key that adds the phone to your tailnet…".into());
            }
            AuthKeyState::NotSetUp => {
                return Err(
                    "Finish the Tailscale setup on the Paired Devices settings page first. Zed needs it to add the phone to your tailnet."
                        .into(),
                );
            }
            AuthKeyState::Failed(error) => {
                return Err(format!(
                    "Couldn't create a key that adds the phone to your tailnet: {error}"
                )
                .into());
            }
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
            tailscale_auth_key,
        })
    }

    /// Handles a Pairing request that didn't come over the tailnet, so no
    /// Tailscale device is recorded for it.
    pub fn pair(
        &mut self,
        request: PairingRequest,
        cx: &mut Context<Self>,
    ) -> Task<Result<PairingResponse, PairingError>> {
        self.pair_from(request, None, cx)
    }

    /// Handles a Pairing request: exchanges a pairing code for a device
    /// token. `peer_address` is where the request came from, so that Revoke
    /// can later remove the phone's Tailscale device.
    pub fn pair_from(
        &mut self,
        request: PairingRequest,
        peer_address: Option<IpAddr>,
        cx: &mut Context<Self>,
    ) -> Task<Result<PairingResponse, PairingError>> {
        let ValidPairingRequest {
            pairing_code,
            device_name,
            push_token,
        } = match validate_pairing_request(request) {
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
        let mut stored = StoredDevice {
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
        let tailscale_device = peer_address.map(|address| {
            let lookup = self.tailscale.device_at(address, cx);
            async move {
                let device = lookup
                    .await
                    .with_context(|| format!("looking up the Tailscale device at {address}"))
                    .log_err()?;
                // Only a phone that joined with Pairing's auth key carries the tag. Any other
                // device at that address is one Revoke must never remove.
                if device.tags.iter().any(|tag| tag == PAIRED_DEVICE_TAG) {
                    Some(device.id)
                } else {
                    log::warn!(
                        "The Pairing request came from Tailscale device {}, which isn't tagged {PAIRED_DEVICE_TAG}, so Revoke won't remove it from the tailnet",
                        device.id
                    );
                    None
                }
            }
        });
        cx.spawn(async move |this, cx| {
            if let Some(tailscale_device) = tailscale_device {
                stored.device.tailscale_device_id = tailscale_device.await;
            }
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

    /// Removes a Paired Device and closes its open connections at once, then
    /// removes the phone from the tailnet.
    pub fn revoke(&mut self, device_id: DeviceId, cx: &mut Context<Self>) -> Task<Result<()>> {
        let Some(index) = self
            .devices
            .iter()
            .position(|stored| stored.device.id == device_id)
        else {
            return Task::ready(Err(anyhow!("there's no Paired Device with ID {device_id}")));
        };
        let revoked = self.devices.remove(index);
        self.connections
            .retain(|connection| connection.device_id != device_id);
        self.paired_devices_changed(cx);

        let db = self.db.clone();
        let delete_record =
            cx.background_spawn(async move { db.delete_device(device_id.as_uuid()).await });
        let client = revoked
            .device
            .tailscale_device_id
            .is_some()
            .then(|| self.oauth_client(cx));
        let tailscale = self.tailscale.clone();
        cx.spawn(async move |this, cx| {
            let name = revoked.device.name.clone();
            if let Err(error) = delete_record.await {
                // The token would work again after a restart, so the device stays paired.
                this.update(cx, |this, cx| {
                    let index = index.min(this.devices.len());
                    this.devices.insert(index, revoked);
                    this.paired_devices_changed(cx);
                })?;
                return Err(error.context(format!("Couldn't revoke {name}")));
            }
            let (Some(tailscale_device_id), Some(client)) =
                (revoked.device.tailscale_device_id, client)
            else {
                bail!(
                    "{name} is revoked, but Zed couldn't remove it from your tailnet because it doesn't know which Tailscale device it is. Remove it in Tailscale's admin console."
                );
            };
            let removed = async {
                let client = client
                    .await
                    .map_err(|error| anyhow!(error))?
                    .context("Zed has no Tailscale OAuth client")?;
                cx.update(|cx| tailscale.delete_device(&client, &tailscale_device_id, cx))
                    .await
            }
            .await;
            removed.with_context(|| {
                format!(
                    "{name} is revoked, but Zed couldn't remove it from your tailnet. Remove it in Tailscale's admin console."
                )
            })
        })
    }

    fn paired_devices_changed(&mut self, cx: &mut Context<Self>) {
        cx.emit(Event::PairedDevicesChanged);
        cx.notify();
        self.update_listener(cx);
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
