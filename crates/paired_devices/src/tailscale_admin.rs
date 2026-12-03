//! Tailscale's admin API, which Zed uses with the user's OAuth client to add
//! phones to the tailnet at Pairing and to remove them at Revoke.

use anyhow::{Context as _, Result, anyhow, bail};
use futures::AsyncReadExt as _;
use gpui::AsyncApp;
use http_client::{AsyncBody, HttpClient, Method, Request, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{fmt, net::Ipv4Addr, time::Duration};

use crate::pairing::PAIRING_CODE_LIFETIME;

const API_URL: &str = "https://api.tailscale.com/api/v2";

/// The tag every Paired Device gets on the tailnet. The tailnet policy
/// snippet lets it reach only this Host's port.
pub const PAIRED_DEVICE_TAG: &str = "tag:zed-paired-device";

/// Where the user pastes the tailnet policy snippet.
pub const ACCESS_CONTROLS_URL: &str = "https://console.tailscale.com/admin/acls";
/// Where the user creates the OAuth client.
pub const TRUST_CREDENTIALS_URL: &str =
    "https://console.tailscale.com/admin/settings/trust-credentials";

/// The OAuth client scopes Zed needs: creating auth keys, and removing devices.
pub const OAUTH_CLIENT_SCOPES: [&str; 2] = ["auth_keys", "devices:core"];

/// A Pairing's auth key is useless once its pairing code has expired.
const AUTH_KEY_EXPIRY: Duration = PAIRING_CODE_LIFETIME;
/// Tailscale's API documents no minimum expiry, but its admin console offers
/// one day as the shortest. If the API turns the shorter expiry down, keys
/// fall back to this one.
const FALLBACK_AUTH_KEY_EXPIRY: Duration = Duration::from_secs(24 * 60 * 60);
const AUTH_KEY_DESCRIPTION: &str = "Zed Pairing";

/// The credential store entry. The store is shared with upstream Zed, so the
/// name is unique to this fork's feature.
const CREDENTIALS_URL: &str = "https://api.tailscale.com/zed-paired-devices";
const CREDENTIALS_USERNAME: &str = "oauth-client";

/// The Tailscale OAuth client the user created for Zed. Both halves live in
/// the operating system's credential store, never in settings files.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthClient {
    pub client_id: String,
    pub client_secret: String,
}

impl fmt::Debug for OAuthClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OAuthClient")
            .field("client_id", &self.client_id)
            .finish_non_exhaustive()
    }
}

impl OAuthClient {
    pub(crate) async fn load(cx: &AsyncApp) -> Result<Option<Self>> {
        let provider = cx.update(|cx| zed_credentials_provider::global(cx));
        let Some((_username, stored)) = provider.read_credentials(CREDENTIALS_URL, cx).await?
        else {
            return Ok(None);
        };
        // The client ID is stored next to the secret, not as the username,
        // because not every credential store keeps usernames.
        let client = serde_json::from_slice(&stored)
            .context("the stored Tailscale OAuth client is unreadable")?;
        Ok(Some(client))
    }

    pub(crate) async fn store(&self, cx: &AsyncApp) -> Result<()> {
        let provider = cx.update(|cx| zed_credentials_provider::global(cx));
        let stored = serde_json::to_vec(self)?;
        provider
            .write_credentials(CREDENTIALS_URL, CREDENTIALS_USERNAME, &stored, cx)
            .await
    }

    pub(crate) async fn forget(cx: &AsyncApp) -> Result<()> {
        let provider = cx.update(|cx| zed_credentials_provider::global(cx));
        provider.delete_credentials(CREDENTIALS_URL, cx).await
    }
}

/// A key that lets one device join the tailnet.
#[derive(Clone, PartialEq, Eq)]
pub struct AuthKey {
    /// The key's ID in the admin API, used to delete it.
    pub id: String,
    /// The secret the device joins with. It goes into the QR code.
    pub key: String,
}

impl fmt::Debug for AuthKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AuthKey")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// What the user pastes into the tailnet policy file. It declares the tag
/// Paired Devices get and lets them reach only this Host's port.
pub fn tailnet_policy_snippet(host_ipv4: Option<Ipv4Addr>, port: u16) -> String {
    let destination = host_ipv4
        .map(|ipv4| ipv4.to_string())
        .unwrap_or_else(|| "THIS-COMPUTERS-TAILNET-ADDRESS".to_string());
    format!(
        r#""tagOwners": {{
  "{PAIRED_DEVICE_TAG}": ["autogroup:admin"],
}},
"grants": [
  {{
    "src": ["{PAIRED_DEVICE_TAG}"],
    "dst": ["{destination}"],
    "ip": ["tcp:{port}"],
  }},
],"#
    )
}

/// A non-success answer from Tailscale's API.
#[derive(Debug)]
struct ApiError {
    action: ApiAction,
    status: StatusCode,
    body: String,
}

impl fmt::Display for ApiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let body = self.body.trim();
        if self.action == ApiAction::SignIn {
            write!(
                formatter,
                "Tailscale rejected the OAuth client. Check its ID and secret"
            )?;
        } else {
            write!(formatter, "Tailscale's API failed {}", self.action)?;
        }
        write!(formatter, " ({})", self.status)?;
        if !body.is_empty() {
            write!(formatter, ": {body}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ApiError {}

/// What the Host asked Tailscale's API to do, for error messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ApiAction {
    SignIn,
    CreateAuthKey,
    DeleteAuthKey,
    DeleteDevice,
}

impl fmt::Display for ApiAction {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            ApiAction::SignIn => "signing in with the OAuth client",
            ApiAction::CreateAuthKey => "creating an auth key",
            ApiAction::DeleteAuthKey => "deleting an auth key",
            ApiAction::DeleteDevice => "removing a device",
        })
    }
}

pub(crate) async fn create_auth_key(
    http_client: &dyn HttpClient,
    client: &OAuthClient,
) -> Result<AuthKey> {
    let token = access_token(http_client, client).await?;
    match request_auth_key(http_client, &token, AUTH_KEY_EXPIRY).await {
        Err(error)
            if error
                .downcast_ref::<ApiError>()
                .is_some_and(|error| error.status == StatusCode::BAD_REQUEST) =>
        {
            request_auth_key(http_client, &token, FALLBACK_AUTH_KEY_EXPIRY)
                .await
                .map_err(|fallback_error| {
                    log::warn!(
                        "creating an auth key with a one-day expiry failed too: {fallback_error:#}"
                    );
                    error
                })
        }
        result => result,
    }
}

pub(crate) async fn delete_auth_key(
    http_client: &dyn HttpClient,
    client: &OAuthClient,
    key_id: &str,
) -> Result<()> {
    let key_id = path_segment(key_id)?;
    let token = access_token(http_client, client).await?;
    delete(
        http_client,
        &token,
        &format!("{API_URL}/tailnet/-/keys/{key_id}"),
        ApiAction::DeleteAuthKey,
    )
    .await
}

pub(crate) async fn delete_device(
    http_client: &dyn HttpClient,
    client: &OAuthClient,
    device_id: &str,
) -> Result<()> {
    let device_id = path_segment(device_id)?;
    let token = access_token(http_client, client).await?;
    delete(
        http_client,
        &token,
        &format!("{API_URL}/device/{device_id}"),
        ApiAction::DeleteDevice,
    )
    .await
}

async fn access_token(http_client: &dyn HttpClient, client: &OAuthClient) -> Result<String> {
    #[derive(Deserialize)]
    struct TokenResponse {
        access_token: String,
    }

    let body = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "client_credentials")
        .append_pair("client_id", &client.client_id)
        .append_pair("client_secret", &client.client_secret)
        .finish();
    let request = Request::builder()
        .method(Method::POST)
        .uri(format!("{API_URL}/oauth/token"))
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json")
        .body(AsyncBody::from(body.into_bytes()))?;
    let body = send(http_client, request, ApiAction::SignIn).await?;
    let response: TokenResponse =
        serde_json::from_str(&body).context("reading Tailscale's access token")?;
    Ok(response.access_token)
}

async fn request_auth_key(
    http_client: &dyn HttpClient,
    token: &str,
    expiry: Duration,
) -> Result<AuthKey> {
    #[derive(Deserialize)]
    struct KeyResponse {
        id: String,
        key: String,
    }

    let body = json!({
        "capabilities": {
            "devices": {
                "create": {
                    "reusable": false,
                    "ephemeral": false,
                    "preauthorized": true,
                    "tags": [PAIRED_DEVICE_TAG],
                }
            }
        },
        "expirySeconds": expiry.as_secs(),
        "description": AUTH_KEY_DESCRIPTION,
    });
    let request = Request::builder()
        .method(Method::POST)
        .uri(format!("{API_URL}/tailnet/-/keys"))
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .body(AsyncBody::from(serde_json::to_vec(&body)?))?;
    let body = send(http_client, request, ApiAction::CreateAuthKey).await?;
    let response: KeyResponse =
        serde_json::from_str(&body).context("reading the auth key Tailscale created")?;
    Ok(AuthKey {
        id: response.id,
        key: response.key,
    })
}

async fn delete(
    http_client: &dyn HttpClient,
    token: &str,
    url: &str,
    action: ApiAction,
) -> Result<()> {
    let request = Request::builder()
        .method(Method::DELETE)
        .uri(url)
        .header("Authorization", format!("Bearer {token}"))
        .body(AsyncBody::empty())?;
    match send(http_client, request, action).await {
        Ok(_) => Ok(()),
        // Already gone: a used single-use key is deleted by Tailscale, and
        // the user may have removed a device by hand.
        Err(error)
            if error
                .downcast_ref::<ApiError>()
                .is_some_and(|error| error.status == StatusCode::NOT_FOUND) =>
        {
            Ok(())
        }
        Err(error) => Err(error),
    }
}

async fn send(
    http_client: &dyn HttpClient,
    request: Request<AsyncBody>,
    action: ApiAction,
) -> Result<String> {
    let mut response = http_client
        .send(request)
        .await
        .with_context(|| format!("reaching Tailscale's API while {action}"))?;
    let mut body = String::new();
    response
        .body_mut()
        .read_to_string(&mut body)
        .await
        .with_context(|| format!("reading Tailscale's answer while {action}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(anyhow!(ApiError {
            action,
            status,
            body,
        }));
    }
    Ok(body)
}

/// IDs go into URL paths. Tailscale's are alphanumeric, so anything else is
/// refused rather than escaped.
fn path_segment(id: &str) -> Result<&str> {
    if id.is_empty()
        || !id
            .chars()
            .all(|character| character.is_ascii_alphanumeric())
    {
        bail!("{id:?} isn't a Tailscale ID");
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use http_client::FakeHttpClient;
    use parking_lot::Mutex;
    use serde_json::Value;
    use std::sync::Arc;

    use crate::tailscale::{SystemTailscale, Tailscale as _};

    #[derive(Clone, Debug, PartialEq)]
    struct SentRequest {
        method: Method,
        uri: String,
        authorization: Option<String>,
        body: String,
    }

    /// Tailscale's API, answering each request with `answer(method, path)`.
    fn fake_api(
        answer: impl Fn(&Method, &str) -> (u16, String) + Send + Sync + 'static,
        cx: &mut TestAppContext,
    ) -> Arc<Mutex<Vec<SentRequest>>> {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let answer = Arc::new(answer);
        let http_client = FakeHttpClient::create({
            let sent = sent.clone();
            move |mut request| {
                let sent = sent.clone();
                let answer = answer.clone();
                async move {
                    let mut body = String::new();
                    request.body_mut().read_to_string(&mut body).await?;
                    let (status, response) = answer(request.method(), request.uri().path());
                    sent.lock().push(SentRequest {
                        method: request.method().clone(),
                        uri: request.uri().to_string(),
                        authorization: request
                            .headers()
                            .get("Authorization")
                            .and_then(|value| value.to_str().ok())
                            .map(str::to_string),
                        body,
                    });
                    Ok(http_client::Response::builder()
                        .status(status)
                        .body(AsyncBody::from(response))?)
                }
            }
        });
        cx.update(|cx| cx.set_http_client(http_client));
        sent
    }

    fn tailnet_api(method: &Method, path: &str) -> (u16, String) {
        match (method.as_str(), path) {
            ("POST", "/api/v2/oauth/token") => (
                200,
                r#"{"access_token":"access-token","token_type":"Bearer","expires_in":3600}"#.into(),
            ),
            ("POST", "/api/v2/tailnet/-/keys") => (
                200,
                r#"{"id":"k123CNTRL","key":"tskey-auth-k123CNTRL-secret","expirySeconds":600}"#
                    .into(),
            ),
            ("DELETE", _) => (200, String::new()),
            _ => (500, "unexpected request".into()),
        }
    }

    fn client() -> OAuthClient {
        OAuthClient {
            client_id: "client-id".into(),
            client_secret: "tskey-client-secret".into(),
        }
    }

    #[gpui::test]
    async fn auth_key_is_single_use_pre_approved_tagged_and_short_lived(cx: &mut TestAppContext) {
        let sent = fake_api(tailnet_api, cx);

        let key = cx
            .update(|cx| SystemTailscale.create_auth_key(&client(), cx))
            .await
            .expect("the key should be created");

        assert_eq!(
            key,
            AuthKey {
                id: "k123CNTRL".into(),
                key: "tskey-auth-k123CNTRL-secret".into(),
            }
        );
        let sent = sent.lock().clone();
        let [token_request, key_request] = sent.as_slice() else {
            panic!("expected a token request and a key request, got {sent:#?}");
        };
        assert_eq!(token_request.method, Method::POST);
        assert_eq!(
            token_request.uri,
            "https://api.tailscale.com/api/v2/oauth/token"
        );
        assert_eq!(
            token_request.body,
            "grant_type=client_credentials&client_id=client-id&client_secret=tskey-client-secret"
        );

        assert_eq!(key_request.method, Method::POST);
        assert_eq!(
            key_request.uri,
            "https://api.tailscale.com/api/v2/tailnet/-/keys"
        );
        assert_eq!(
            key_request.authorization.as_deref(),
            Some("Bearer access-token")
        );
        assert_eq!(
            serde_json::from_str::<Value>(&key_request.body).expect("the body should be JSON"),
            json!({
                "capabilities": {
                    "devices": {
                        "create": {
                            "reusable": false,
                            "ephemeral": false,
                            "preauthorized": true,
                            "tags": ["tag:zed-paired-device"],
                        }
                    }
                },
                "expirySeconds": 600,
                "description": "Zed Pairing",
            })
        );
    }

    #[gpui::test]
    async fn auth_key_falls_back_to_a_day_when_the_short_expiry_is_refused(
        cx: &mut TestAppContext,
    ) {
        let key_requests = Arc::new(Mutex::new(0));
        let sent = fake_api(
            {
                let key_requests = key_requests.clone();
                move |method, path| {
                    if path == "/api/v2/tailnet/-/keys" {
                        let mut key_requests = key_requests.lock();
                        *key_requests += 1;
                        if *key_requests == 1 {
                            return (400, r#"{"message":"invalid expiry"}"#.into());
                        }
                    }
                    tailnet_api(method, path)
                }
            },
            cx,
        );

        cx.update(|cx| SystemTailscale.create_auth_key(&client(), cx))
            .await
            .expect("the fallback key should be created");

        let expiries = sent
            .lock()
            .iter()
            .filter(|request| request.uri.ends_with("/keys"))
            .map(|request| {
                serde_json::from_str::<Value>(&request.body).expect("the body should be JSON")
                    ["expirySeconds"]
                    .clone()
            })
            .collect::<Vec<_>>();
        assert_eq!(expiries, [json!(600), json!(86400)]);
    }

    #[gpui::test]
    async fn wrong_credentials_are_reported(cx: &mut TestAppContext) {
        let sent = fake_api(
            |method, path| match path {
                "/api/v2/oauth/token" => (401, r#"{"message":"invalid client"}"#.into()),
                _ => tailnet_api(method, path),
            },
            cx,
        );

        let error = cx
            .update(|cx| SystemTailscale.create_auth_key(&client(), cx))
            .await
            .expect_err("wrong credentials should fail");

        let message = format!("{error:#}");
        assert!(
            message.contains("Check its ID and secret") && message.contains("invalid client"),
            "unexpected message: {message}"
        );
        assert_eq!(sent.lock().len(), 1, "no key should be requested");
    }

    #[gpui::test]
    async fn deletes_keys_and_devices(cx: &mut TestAppContext) {
        let sent = fake_api(tailnet_api, cx);

        cx.update(|cx| SystemTailscale.delete_auth_key(&client(), "k123CNTRL", cx))
            .await
            .expect("the key should be deleted");
        cx.update(|cx| SystemTailscale.delete_device(&client(), "nPhone1CNTRL", cx))
            .await
            .expect("the device should be removed");

        let deletes = sent
            .lock()
            .iter()
            .filter(|request| request.method == Method::DELETE)
            .map(|request| (request.uri.clone(), request.authorization.clone()))
            .collect::<Vec<_>>();
        assert_eq!(
            deletes,
            [
                (
                    "https://api.tailscale.com/api/v2/tailnet/-/keys/k123CNTRL".to_string(),
                    Some("Bearer access-token".to_string())
                ),
                (
                    "https://api.tailscale.com/api/v2/device/nPhone1CNTRL".to_string(),
                    Some("Bearer access-token".to_string())
                ),
            ]
        );
    }

    #[gpui::test]
    async fn deleting_what_is_already_gone_succeeds(cx: &mut TestAppContext) {
        fake_api(
            |method, path| match method.as_str() {
                "DELETE" => (404, r#"{"message":"not found"}"#.into()),
                _ => tailnet_api(method, path),
            },
            cx,
        );

        cx.update(|cx| SystemTailscale.delete_auth_key(&client(), "k123CNTRL", cx))
            .await
            .expect("a used key is already gone");
        cx.update(|cx| SystemTailscale.delete_device(&client(), "nPhone1CNTRL", cx))
            .await
            .expect("a device removed by hand is already gone");
    }

    #[gpui::test]
    async fn ids_that_are_not_tailscale_ids_are_refused(cx: &mut TestAppContext) {
        let sent = fake_api(tailnet_api, cx);

        let refused = cx
            .update(|cx| SystemTailscale.delete_device(&client(), "../keys/k1", cx))
            .await;

        assert!(refused.is_err());
        assert!(sent.lock().is_empty());
    }

    #[gpui::test]
    async fn the_client_is_kept_in_the_credential_store(cx: &mut TestAppContext) {
        let credentials =
            Arc::new(credentials_provider::test_support::FakeCredentialsProvider::default());
        cx.update(|cx| {
            cx.set_global(zed_credentials_provider::ZedCredentialsProvider(
                credentials.clone(),
            ))
        });

        let loaded = cx
            .update(|cx| {
                cx.spawn(async move |cx| {
                    client().store(cx).await?;
                    OAuthClient::load(cx).await
                })
            })
            .await
            .expect("the client should be stored and read back");
        assert_eq!(loaded, Some(client()));

        let forgotten = cx
            .update(|cx| {
                cx.spawn(async move |cx| {
                    OAuthClient::forget(cx).await?;
                    OAuthClient::load(cx).await
                })
            })
            .await
            .expect("the client should be forgotten");
        assert_eq!(forgotten, None);
    }

    #[test]
    fn policy_snippet_lets_the_tag_reach_only_this_hosts_port() {
        assert_eq!(
            tailnet_policy_snippet(Some(Ipv4Addr::new(100, 101, 102, 103)), 43210),
            r#""tagOwners": {
  "tag:zed-paired-device": ["autogroup:admin"],
},
"grants": [
  {
    "src": ["tag:zed-paired-device"],
    "dst": ["100.101.102.103"],
    "ip": ["tcp:43210"],
  },
],"#
        );
    }
}
