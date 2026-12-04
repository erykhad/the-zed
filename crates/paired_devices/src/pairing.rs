use anyhow::{Context as _, Result};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use gpui::{Context, EventEmitter, SharedString, Task};
use rand::{TryRngCore as _, rngs::OsRng};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{fmt, net::Ipv4Addr, time::Duration, time::Instant};

use crate::{host::PairedDevice, tailscale_admin::AuthKey};

/// The version of [`PairingPayload`]. The mobile app refuses payloads with a
/// version it doesn't know.
pub const PAIRING_PAYLOAD_VERSION: u32 = 1;

/// How long a pairing code works after the Pair a Device dialog shows it.
pub const PAIRING_CODE_LIFETIME: Duration = Duration::from_secs(10 * 60);

const MAX_DEVICE_NAME_CHARS: usize = 64;
const MAX_PUSH_TOKEN_BYTES: usize = 4096;

/// What the Pair a Device dialog's QR code holds, as JSON. It tells the
/// mobile app where to find this Host and how to pair with it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingPayload {
    pub version: u32,
    pub host_name: String,
    pub tailnet_ipv4: Ipv4Addr,
    pub magic_dns_name: Option<String>,
    pub port: u16,
    pub pairing_code: String,
    /// A single-use key that adds the phone to the tailnet, so that it
    /// doesn't need the Tailscale app.
    pub tailscale_auth_key: String,
}

// Leaves out the pairing code and auth key, so that logging a payload can't leak them.
impl fmt::Debug for PairingPayload {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PairingPayload")
            .field("version", &self.version)
            .field("host_name", &self.host_name)
            .field("tailnet_ipv4", &self.tailnet_ipv4)
            .field("magic_dns_name", &self.magic_dns_name)
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

/// The body of a Pairing request.
#[derive(Clone, Serialize, Deserialize)]
pub struct PairingRequest {
    pub pairing_code: String,
    pub device_name: String,
    /// Stored for push notifications, which a later version will send.
    #[serde(default)]
    pub push_token: Option<String>,
}

impl fmt::Debug for PairingRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PairingRequest")
            .field("device_name", &self.device_name)
            .finish_non_exhaustive()
    }
}

/// The answer to a successful Pairing request. The device token is shown
/// only here; the Host keeps just its hash.
#[derive(Clone, Serialize, Deserialize)]
pub struct PairingResponse {
    pub device_id: String,
    pub device_token: String,
}

impl fmt::Debug for PairingResponse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PairingResponse")
            .field("device_id", &self.device_id)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub enum PairingError {
    /// The code is unknown, was already used, has expired, or its dialog was
    /// closed.
    InvalidCode,
    InvalidRequest(String),
    Internal(anyhow::Error),
}

impl PairingError {
    /// A stable identifier the mobile app can match on.
    pub fn code(&self) -> &'static str {
        match self {
            PairingError::InvalidCode => "invalid_pairing_code",
            PairingError::InvalidRequest(_) => "invalid_request",
            PairingError::Internal(_) => "internal_error",
        }
    }
}

impl fmt::Display for PairingError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PairingError::InvalidCode => write!(
                formatter,
                "This pairing code is invalid or has expired. Show a new code in Zed and scan it again."
            ),
            PairingError::InvalidRequest(message) => write!(formatter, "{message}"),
            PairingError::Internal(error) => write!(formatter, "Pairing failed: {error:#}"),
        }
    }
}

impl std::error::Error for PairingError {}

/// A Pairing request whose fields are within limits.
pub(crate) struct ValidPairingRequest {
    pub pairing_code: String,
    pub device_name: SharedString,
    pub push_token: Option<String>,
}

pub(crate) fn validate_pairing_request(
    request: PairingRequest,
) -> Result<ValidPairingRequest, PairingError> {
    let device_name = request.device_name.trim();
    if device_name.is_empty() {
        return Err(PairingError::InvalidRequest(
            "The device name is empty.".into(),
        ));
    }
    if device_name.chars().count() > MAX_DEVICE_NAME_CHARS {
        return Err(PairingError::InvalidRequest(format!(
            "The device name is longer than {MAX_DEVICE_NAME_CHARS} characters."
        )));
    }
    if request
        .push_token
        .as_ref()
        .is_some_and(|push_token| push_token.len() > MAX_PUSH_TOKEN_BYTES)
    {
        return Err(PairingError::InvalidRequest(format!(
            "The push token is longer than {MAX_PUSH_TOKEN_BYTES} bytes."
        )));
    }
    Ok(ValidPairingRequest {
        pairing_code: request.pairing_code,
        device_name: SharedString::from(device_name.to_string()),
        push_token: request.push_token,
    })
}

#[derive(Clone, Debug, PartialEq)]
pub enum PairingState {
    Waiting,
    Expired,
    /// A device sent the code and the Host is saving it.
    Pairing,
    Paired(PairedDevice),
    Failed(SharedString),
}

/// The tailnet auth key of a Pairing session.
#[derive(Clone, Debug, PartialEq)]
pub enum AuthKeyState {
    Creating,
    /// Tailscale admin access isn't set up, so Zed can't create a key.
    NotSetUp,
    Ready(AuthKey),
    Failed(SharedString),
}

#[derive(Clone, Debug)]
pub enum PairingEvent {
    Paired(PairedDevice),
}

/// One opening of the Pair a Device dialog. Its pairing code works only
/// while this entity is alive, so closing the dialog, which releases it,
/// invalidates the code.
pub struct PairingSession {
    code: String,
    expires_at: Instant,
    state: PairingState,
    auth_key: AuthKeyState,
    /// Bumped whenever a new key is requested, so that a key that arrives
    /// after it was superseded is recognised as unused.
    auth_key_request: usize,
    _expiry: Task<()>,
}

impl EventEmitter<PairingEvent> for PairingSession {}

impl PairingSession {
    pub(crate) fn new(code: String, cx: &mut Context<Self>) -> Self {
        let (expires_at, expiry) = Self::start_expiry(cx);
        Self {
            code,
            expires_at,
            state: PairingState::Waiting,
            auth_key: AuthKeyState::Creating,
            auth_key_request: 0,
            _expiry: expiry,
        }
    }

    fn start_expiry(cx: &mut Context<Self>) -> (Instant, Task<()>) {
        let expires_at = cx.background_executor().now() + PAIRING_CODE_LIFETIME;
        let expiry = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(PAIRING_CODE_LIFETIME).await;
            this.update(cx, |this, cx| {
                if this.state == PairingState::Waiting {
                    this.state = PairingState::Expired;
                    cx.notify();
                }
            })
            .ok();
        });
        (expires_at, expiry)
    }

    pub fn code(&self) -> &str {
        &self.code
    }

    pub fn state(&self) -> &PairingState {
        &self.state
    }

    pub fn auth_key(&self) -> &AuthKeyState {
        &self.auth_key
    }

    /// Starts waiting for a new auth key. Returns the request's number and
    /// the key it replaces, which the caller deletes.
    pub(crate) fn request_auth_key(&mut self, cx: &mut Context<Self>) -> (usize, Option<AuthKey>) {
        self.auth_key_request += 1;
        let replaced = self.take_auth_key();
        self.auth_key = AuthKeyState::Creating;
        cx.notify();
        (self.auth_key_request, replaced)
    }

    /// Records the outcome of auth key request `request`. Returns false when
    /// a newer request superseded it, so its key is unused.
    pub(crate) fn finish_auth_key_request(
        &mut self,
        request: usize,
        auth_key: AuthKeyState,
        cx: &mut Context<Self>,
    ) -> bool {
        if request != self.auth_key_request {
            return false;
        }
        self.auth_key = auth_key;
        cx.notify();
        true
    }

    pub(crate) fn take_auth_key(&mut self) -> Option<AuthKey> {
        match std::mem::replace(&mut self.auth_key, AuthKeyState::Creating) {
            AuthKeyState::Ready(key) => Some(key),
            other => {
                self.auth_key = other;
                None
            }
        }
    }

    /// Replaces an expired or failed code with a new one.
    pub fn renew(&mut self, cx: &mut Context<Self>) -> Result<()> {
        let code = generate_pairing_code()?;
        let (expires_at, expiry) = Self::start_expiry(cx);
        self.code = code;
        self.expires_at = expires_at;
        self._expiry = expiry;
        self.state = PairingState::Waiting;
        cx.notify();
        Ok(())
    }

    pub(crate) fn accepts(&self, code: &str, now: Instant) -> bool {
        self.state == PairingState::Waiting
            && now < self.expires_at
            && constant_time_eq(code.as_bytes(), self.code.as_bytes())
    }

    pub(crate) fn set_state(&mut self, state: PairingState, cx: &mut Context<Self>) {
        if let PairingState::Paired(device) = &state {
            cx.emit(PairingEvent::Paired(device.clone()));
        }
        self.state = state;
        cx.notify();
    }
}

/// Compares without stopping at the first difference, so the time a Pairing request takes
/// doesn't tell a guesser how much of the code it got right.
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0u8, |difference, (left, right)| difference | (left ^ right))
            == 0
}

pub(crate) fn generate_pairing_code() -> Result<String> {
    Ok(URL_SAFE_NO_PAD.encode(random_bytes::<16>()?))
}

/// A Paired Device's secret. Devices present it in the `Authorization`
/// header of every connection.
pub(crate) struct DeviceToken(String);

impl DeviceToken {
    pub fn generate() -> Result<Self> {
        Ok(Self(URL_SAFE_NO_PAD.encode(random_bytes::<32>()?)))
    }

    pub fn hash(&self) -> TokenHash {
        TokenHash::of(&self.0)
    }

    pub fn into_string(self) -> String {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TokenHash([u8; 32]);

impl TokenHash {
    pub fn of(token: &str) -> Self {
        Self(Sha256::digest(token.as_bytes()).into())
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        Ok(Self(
            bytes
                .try_into()
                .context("a stored token hash has the wrong length")?,
        ))
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    OsRng
        .try_fill_bytes(&mut bytes)
        .context("reading random bytes from the operating system")?;
    Ok(bytes)
}
