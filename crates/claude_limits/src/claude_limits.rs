use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow, bail};
use chrono::{DateTime, TimeDelta, Utc};
use futures::{AsyncReadExt as _, FutureExt as _, future::BoxFuture};
use http_client::{
    AsyncBody, HttpClient, HttpRequestExt as _, RedirectPolicy, Request, StatusCode,
};
use serde::Deserialize;

/// The id Zed and the Host know Claude Agent by. Only it reports Claude's usage limits.
pub const CLAUDE_AGENT_ID: &str = "claude-acp";

/// Where `claude-agent-acp` puts the Agent SDK's rate limit info in a usage update.
pub const RATE_LIMIT_META_KEY: &str = "_claude/rateLimit";

/// The message Claude Code sends itself when it continues after a usage limit.
pub const CONTINUE_AFTER_USAGE_LIMIT_PROMPT: &str = "Your claude.ai usage limit has reset. \
    Continue the task you were working on when the limit was reached; \
    do not repeat work that is already complete.";

/// Like Claude Code, give up rather than keep continuing a thread that a limit
/// keeps stopping.
pub const MAX_AUTOMATIC_CONTINUES: usize = 2;
/// Claude Code also waits a little past the reset before it continues.
pub const CONTINUE_DELAY_AFTER_RESET: TimeDelta = TimeDelta::seconds(90);
/// The usage check needs up to a minute to report a limit that Claude Agent
/// didn't give a reset time for.
pub const RESET_TIME_LOOKUP_TIMEOUT: Duration = Duration::from_secs(3 * 60);
pub const USAGE_LIMIT_CHECK_INTERVAL: Duration = Duration::from_secs(30);

/// The Agent SDK's `USAGE_LIMIT_ERROR_PREFIXES`: how Claude Code begins the
/// message it reports when a claude.ai usage limit stops a turn.
const USAGE_LIMIT_MESSAGE_PREFIXES: &[&str] = &[
    "You've hit your",
    "You've reached your",
    "You're out of usage credits",
    "Your org is out of usage · add funds to continue",
    "Your org is out of usage · contact your admin",
    "Your seat type doesn't include usage credits",
    "Your seat type doesn't include usage",
    "Your usage allocation has been disabled by your admin",
    "Your group's usage limit is set to $0",
    "Fable 5 requires usage credits",
    "You're out of extra usage",
    "Your seat type doesn't include extra usage",
];

/// Claude Code's message, if `error_message`, the message of the ACP error
/// that stopped a turn, is a claude.ai usage limit.
pub fn usage_limit_message(error_message: &str) -> Option<&str> {
    // claude-agent-acp can fail the turn with an internal error, and the ACP
    // SDK puts this in front of the message.
    let message = error_message
        .strip_prefix("Internal error: ")
        .unwrap_or(error_message);
    USAGE_LIMIT_MESSAGE_PREFIXES
        .iter()
        .any(|prefix| message.starts_with(prefix))
        .then_some(message)
}

/// When the usage limit that stopped a turn resets, from the first source
/// that says, in the order both Zed and the Host read them: the turn error's
/// own rate limit info (`data.rateLimit`), then the rate limit info that
/// Claude Agent reported in the session's usage updates, then the limits that
/// the usage endpoint reports as used up.
///
/// Claude Agent reports the time while a turn runs into the limit, but not
/// when a turn starts at it. The usage endpoint fills that gap.
pub fn usage_limit_resets_at(
    turn_error_data: Option<&serde_json::Value>,
    usage_update_rate_limit_info: Option<&serde_json::Value>,
    checked_usage: Option<&Usage>,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let ahead = |resets_at: &DateTime<Utc>| *resets_at > now;
    let reported = |rate_limit_info: Option<&serde_json::Value>| {
        rate_limit_info.and_then(rejected_until).filter(ahead)
    };
    reported(turn_error_data.and_then(|data| data.get("rateLimit")))
        .or_else(|| reported(usage_update_rate_limit_info))
        .or_else(|| {
            checked_usage
                .and_then(|usage| usage.exhausted_until(now))
                .filter(ahead)
        })
}

/// When the limit that rate limit info rejected a request for resets.
pub fn rejected_until(rate_limit_info: &serde_json::Value) -> Option<DateTime<Utc>> {
    let info = RateLimitInfo::deserialize(rate_limit_info).ok()?;
    if info.status != Some(LimitStatus::Rejected) {
        return None;
    }
    DateTime::from_timestamp(info.resets_at?, 0)
}

#[derive(Clone, Debug, Deserialize)]
pub struct UsageWindow {
    /// Percentage from 0 to 100.
    pub utilization: Option<f32>,
    pub resets_at: Option<DateTime<Utc>>,
}

/// The usage endpoint's response.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Usage {
    pub five_hour: Option<UsageWindow>,
    pub seven_day: Option<UsageWindow>,
    pub seven_day_opus: Option<UsageWindow>,
    pub seven_day_sonnet: Option<UsageWindow>,
}

pub struct Limit {
    pub name: &'static str,
    pub percent: f32,
    pub resets_at: Option<DateTime<Utc>>,
}

impl Limit {
    fn new(name: &'static str, window: Option<&UsageWindow>) -> Option<Self> {
        let window = window?;
        Some(Self {
            name,
            percent: window.utilization?,
            resets_at: window.resets_at,
        })
    }

    /// A stale response says nothing about the window that started after a reset.
    pub fn has_reset(&self, now: DateTime<Utc>) -> bool {
        self.resets_at.is_some_and(|resets_at| resets_at <= now)
    }
}

impl Usage {
    /// The reported limits, the 5-hour session first.
    pub fn limits(&self) -> impl Iterator<Item = Limit> {
        [
            Limit::new("5-hour session", self.five_hour.as_ref()),
            Limit::new("Weekly", self.seven_day.as_ref()),
            Limit::new("Weekly (Opus)", self.seven_day_opus.as_ref()),
            Limit::new("Weekly (Sonnet)", self.seven_day_sonnet.as_ref()),
        ]
        .into_iter()
        .flatten()
    }

    pub fn apply_live_update(&mut self, update: &LiveUpdate, now: DateTime<Utc>) {
        let slot = match update.kind {
            LimitKind::FiveHour => &mut self.five_hour,
            LimitKind::SevenDay => &mut self.seven_day,
            LimitKind::SevenDayOpus => &mut self.seven_day_opus,
            LimitKind::SevenDaySonnet => &mut self.seven_day_sonnet,
            LimitKind::Other => return,
        };
        let mut window = update.window.clone();
        window.resets_at = window.resets_at.or_else(|| {
            slot.as_ref()?
                .resets_at
                .filter(|resets_at| *resets_at > now)
        });
        *slot = Some(window);
    }

    /// When the latest of the limits that are used up resets.
    pub fn exhausted_until(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.limits()
            .filter(|limit| limit.percent >= 100. && !limit.has_reset(now))
            .filter_map(|limit| limit.resets_at)
            .max()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitKind {
    FiveHour,
    SevenDay,
    SevenDayOpus,
    SevenDaySonnet,
    #[serde(other)]
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum LimitStatus {
    Rejected,
    #[serde(other)]
    Other,
}

/// The Agent SDK's `SDKRateLimitInfo`. Unlike the usage endpoint, it reports
/// utilization as a fraction and the reset time in Unix seconds.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RateLimitInfo {
    status: Option<LimitStatus>,
    rate_limit_type: Option<LimitKind>,
    utilization: Option<f32>,
    resets_at: Option<i64>,
}

/// Rate limit info that Claude Agent reported for one of the limits that the
/// usage endpoint reports.
#[derive(Clone, Debug)]
pub struct LiveUpdate {
    pub kind: LimitKind,
    pub window: UsageWindow,
}

impl LiveUpdate {
    /// Returns `None` if there's no percentage for a limit that the usage
    /// endpoint reports.
    pub fn parse(rate_limit_info: &serde_json::Value) -> Option<Self> {
        let info = match RateLimitInfo::deserialize(rate_limit_info) {
            Ok(info) => info,
            Err(error) => {
                log::warn!("Unexpected Claude rate limit info: {error}");
                return None;
            }
        };
        let kind = info.rate_limit_type?;
        if matches!(kind, LimitKind::Other) {
            return None;
        }
        Some(Self {
            kind,
            window: UsageWindow {
                utilization: Some(info.utilization? * 100.),
                resets_at: info
                    .resets_at
                    .and_then(|seconds| DateTime::from_timestamp(seconds, 0)),
            },
        })
    }
}

const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const OAUTH_BETA: &str = "oauth-2025-04-20";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Where Claude Code keeps its credentials, so that tests can fake them.
pub trait CredentialStore: Send + Sync {
    /// The contents of the file at `path`, or `None` if there's no file there.
    fn read_file<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<Option<Vec<u8>>>>;

    /// The macOS Keychain item that Claude Code keeps its credentials in, or
    /// `None` without one.
    fn read_keychain(&self) -> BoxFuture<'_, Result<Option<Vec<u8>>>>;

    /// The configuration directory Claude Code was told to use instead of
    /// its default one.
    fn custom_config_directory(&self) -> Option<PathBuf> {
        custom_config_directory()
    }
}

/// This machine's files and Keychain.
#[derive(Default)]
pub struct SystemCredentialStore {
    config_directory: Option<PathBuf>,
}

impl SystemCredentialStore {
    /// Reads the credentials of a Claude Code that runs with
    /// `CLAUDE_CONFIG_DIR` set to `config_directory`, or with this process's
    /// `CLAUDE_CONFIG_DIR` when that's `None`.
    pub fn new(config_directory: Option<PathBuf>) -> Self {
        Self { config_directory }
    }
}

impl CredentialStore for SystemCredentialStore {
    fn read_file<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<Option<Vec<u8>>>> {
        async move {
            if !smol::fs::metadata(path)
                .await
                .is_ok_and(|metadata| metadata.is_file())
            {
                return Ok(None);
            }
            Ok(Some(smol::fs::read(path).await?))
        }
        .boxed()
    }

    fn read_keychain(&self) -> BoxFuture<'_, Result<Option<Vec<u8>>>> {
        read_keychain_credentials().boxed()
    }

    fn custom_config_directory(&self) -> Option<PathBuf> {
        self.config_directory
            .clone()
            .filter(|directory| !directory.as_os_str().is_empty())
            .or_else(custom_config_directory)
    }
}

/// Claude Code's credentials in the macOS Keychain, or `None` without them or
/// on other platforms.
pub async fn read_keychain_credentials() -> Result<Option<Vec<u8>>> {
    #[cfg(target_os = "macos")]
    {
        const ITEM_NOT_FOUND_EXIT_CODE: i32 = 44;

        let output = util::command::new_command("/usr/bin/security")
            .args([
                "find-generic-password",
                "-s",
                "Claude Code-credentials",
                "-w",
            ])
            .output()
            .await
            .context("Couldn't read the macOS Keychain")?;
        if output.status.success() {
            Ok(Some(output.stdout))
        } else if output.status.code() == Some(ITEM_NOT_FOUND_EXIT_CODE) {
            Ok(None)
        } else {
            bail!("Couldn't read Claude Code credentials from the macOS Keychain")
        }
    }
    #[cfg(not(target_os = "macos"))]
    Ok(None)
}

#[derive(Deserialize)]
struct CredentialsFile {
    #[serde(rename = "claudeAiOauth")]
    claude_ai_oauth: Option<OauthCredentials>,
}

// Deliberately not `Debug`, so that the token can't end up in logs.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OauthCredentials {
    access_token: String,
    /// Milliseconds since the Unix epoch.
    expires_at: Option<i64>,
}

fn parse_credentials(contents: &[u8]) -> Result<Option<OauthCredentials>> {
    // The parse error is dropped because it can quote values from the file.
    let file: CredentialsFile = serde_json::from_slice(contents)
        .map_err(|_| anyhow!("Couldn't parse Claude Code credentials"))?;
    Ok(file.claude_ai_oauth)
}

fn custom_config_directory() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|directory| !directory.is_empty())
        .map(PathBuf::from)
}

pub fn credentials_path() -> PathBuf {
    credentials_path_in(custom_config_directory())
}

fn credentials_path_in(custom_config_directory: Option<PathBuf>) -> PathBuf {
    custom_config_directory
        .unwrap_or_else(|| util::paths::home_dir().join(".claude"))
        .join(".credentials.json")
}

/// Claude Code's own settings, which name the account it's signed in with.
pub fn claude_config_path() -> PathBuf {
    custom_config_directory()
        .unwrap_or_else(|| util::paths::home_dir().clone())
        .join(".claude.json")
}

/// Returns `None` when Claude Code isn't signed in with a Claude account.
async fn load_credentials(store: &dyn CredentialStore) -> Result<Option<OauthCredentials>> {
    let custom_config_directory = store.custom_config_directory();
    // Claude Code only uses the Keychain for its default configuration directory.
    if custom_config_directory.is_none()
        && let Some(contents) = store.read_keychain().await?
    {
        return parse_credentials(&contents);
    }

    match store
        .read_file(&credentials_path_in(custom_config_directory))
        .await
        .context("Couldn't read Claude Code credentials")?
    {
        Some(contents) => parse_credentials(&contents),
        None => Ok(None),
    }
}

/// Asks Claude's OAuth usage endpoint for the usage of the account that Claude
/// Code is signed in with. Returns `None` when it isn't signed in with a
/// Claude account.
pub async fn fetch_usage(
    credential_store: &dyn CredentialStore,
    http_client: &dyn HttpClient,
    now: DateTime<Utc>,
) -> Result<Option<Usage>> {
    let Some(credentials) = load_credentials(credential_store).await? else {
        return Ok(None);
    };

    // Refreshing the token here could rotate Claude Code's refresh token and
    // sign the user out, so leave that to Claude Code.
    if credentials
        .expires_at
        .is_some_and(|expires_at| expires_at <= now.timestamp_millis())
    {
        bail!("Claude Code login expired. Use Claude Code to renew it.");
    }

    let request = Request::get(USAGE_URL)
        .follow_redirects(RedirectPolicy::NoFollow)
        .timeout(REQUEST_TIMEOUT)
        .header(
            "Authorization",
            format!("Bearer {}", credentials.access_token),
        )
        .header("anthropic-beta", OAUTH_BETA)
        .body(AsyncBody::default())?;
    let mut response = http_client
        .send(request)
        .await
        .context("Couldn't reach Anthropic")?;

    match response.status() {
        status if status.is_success() => {}
        StatusCode::UNAUTHORIZED => {
            bail!("Anthropic rejected the Claude Code login. Sign in to Claude Code again.")
        }
        StatusCode::TOO_MANY_REQUESTS => {
            bail!("Anthropic is rate limiting usage requests")
        }
        status => bail!("Anthropic returned {status} for the usage request"),
    }

    let mut body = Vec::new();
    response.body_mut().read_to_end(&mut body).await?;
    let usage = serde_json::from_slice(&body).context("Unexpected usage response")?;
    Ok(Some(usage))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::executor::block_on;
    use http_client::{FakeHttpClient, Response};
    use std::{
        collections::HashMap,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    const RESPONSE: &str = r#"{
        "five_hour": {"utilization": 42.0, "resets_at": "2030-01-01T05:00:00.123456+00:00"},
        "seven_day": {"utilization": 12.5, "resets_at": null},
        "seven_day_opus": null,
        "seven_day_sonnet": {"utilization": null, "resets_at": null},
        "extra_usage": {"is_enabled": false}
    }"#;

    /// Recorded from Claude Code sessions that ran into the 5-hour limit: the
    /// Agent SDK's error text and the `rate_limit_info` that came with it,
    /// which `claude-agent-acp` forwards as the `_claude/rateLimit` metadata.
    const RECORDED_LIMIT_MESSAGE: &str =
        "You've hit your 5-hour limit · resets 9pm (Europe/Warsaw)";
    const RECORDED_RATE_LIMIT_INFO: &str = r#"{"status":"rejected","resetsAt":1796500800,"rateLimitType":"five_hour","overageStatus":"rejected","overageDisabledReason":"org_level_disabled","isUsingOverage":false}"#;
    const RECORDED_RESET: &str = "2026-12-05T20:00:00Z";

    fn timestamp(text: &str) -> DateTime<Utc> {
        text.parse().expect("valid timestamp")
    }

    fn recorded_rate_limit_info() -> serde_json::Value {
        serde_json::from_str(RECORDED_RATE_LIMIT_INFO).expect("valid rate limit info")
    }

    #[test]
    fn test_usage_limit_message() {
        let recorded = [
            RECORDED_LIMIT_MESSAGE,
            "You've hit your 5-hour limit · resets 12:40am (Europe/Warsaw)",
            "You've hit your limit · resets 3pm (Europe/Warsaw)",
        ];
        for limit in recorded {
            // claude-agent-acp reports a limit that came with rate limit info
            // as ACP's "Quota exceeded" with Claude Code's text, and any other
            // as an internal error.
            assert_eq!(usage_limit_message(limit), Some(limit));
            assert_eq!(
                usage_limit_message(&format!("Internal error: {limit}")),
                Some(limit)
            );
        }

        for other in [
            "Internal error: API Error: Can't reach the API server — check your internet or DNS (ENOTFOUND)",
            "Internal error: Claude is temporarily overloaded.",
            "Something else. You've hit your limit",
            "Quota exceeded",
        ] {
            assert_eq!(usage_limit_message(other), None, "{other}");
        }
    }

    #[test]
    fn test_rejected_until() {
        assert_eq!(
            rejected_until(&recorded_rate_limit_info()),
            Some(timestamp(RECORDED_RESET))
        );

        let info = |status: &str| {
            serde_json::json!({
                "status": status,
                "rateLimitType": "five_hour",
                "utilization": 1.0,
                "resetsAt": 1893474000,
            })
        };
        assert_eq!(
            rejected_until(&info("rejected")),
            Some(timestamp("2030-01-01T05:00:00Z"))
        );
        assert_eq!(rejected_until(&info("allowed_warning")), None);
        assert_eq!(
            rejected_until(&serde_json::json!({"status": "rejected"})),
            None
        );
    }

    #[test]
    fn test_usage_limit_resets_at_reads_the_first_source_that_says() {
        let before = timestamp("2026-12-05T18:00:00Z");
        let usage_update_info = recorded_rate_limit_info();
        let turn_error_data = serde_json::json!({
            "errorKind": "rate_limit",
            "rateLimit": {"status": "rejected", "resetsAt": 1796544000},
        });
        let checked: Usage = serde_json::from_str(
            r#"{"seven_day": {"utilization": 100.0, "resets_at": "2026-12-07T00:00:00Z"}}"#,
        )
        .expect("valid response");

        assert_eq!(
            usage_limit_resets_at(
                Some(&turn_error_data),
                Some(&usage_update_info),
                Some(&checked),
                before
            ),
            Some(timestamp("2026-12-06T08:00:00Z")),
            "the turn error's own rate limit info comes first"
        );
        assert_eq!(
            usage_limit_resets_at(None, Some(&usage_update_info), Some(&checked), before),
            Some(timestamp(RECORDED_RESET)),
            "then the usage updates' rate limit info"
        );
        assert_eq!(
            usage_limit_resets_at(None, None, Some(&checked), before),
            Some(timestamp("2026-12-07T00:00:00Z")),
            "then the usage endpoint"
        );
        assert_eq!(
            usage_limit_resets_at(
                None,
                Some(&usage_update_info),
                Some(&checked),
                timestamp("2026-12-05T21:00:00Z")
            ),
            Some(timestamp("2026-12-07T00:00:00Z")),
            "a reset time that has passed says nothing"
        );
        assert_eq!(usage_limit_resets_at(None, None, None, before), None);
    }

    #[test]
    fn test_parse_live_update() {
        let update = LiveUpdate::parse(&serde_json::json!({
            "status": "allowed_warning",
            "rateLimitType": "seven_day",
            "utilization": 0.5,
            "resetsAt": 1893474000,
        }))
        .expect("valid rate limit info");
        assert_eq!(update.kind, LimitKind::SevenDay);
        assert_eq!(update.window.utilization, Some(50.));
        assert_eq!(
            update.window.resets_at,
            Some(timestamp("2030-01-01T05:00:00Z"))
        );

        for ignored in [
            serde_json::json!({"status": "allowed", "rateLimitType": "five_hour"}),
            serde_json::json!({"status": "allowed", "utilization": 0.5}),
            serde_json::json!({"rateLimitType": "overage", "utilization": 0.5}),
            // A rejection reports no utilization.
            recorded_rate_limit_info(),
        ] {
            assert!(LiveUpdate::parse(&ignored).is_none(), "{ignored}");
        }
    }

    #[test]
    fn test_exhausted_until() {
        let usage: Usage = serde_json::from_str(
            r#"{
                "five_hour": {"utilization": 100.0, "resets_at": "2030-01-01T05:00:00Z"},
                "seven_day": {"utilization": 100.0, "resets_at": "2030-01-03T00:00:00Z"},
                "seven_day_sonnet": {"utilization": 20.0, "resets_at": "2030-01-05T00:00:00Z"}
            }"#,
        )
        .expect("valid response");
        assert_eq!(
            usage.exhausted_until(timestamp("2030-01-01T02:00:00Z")),
            Some(timestamp("2030-01-03T00:00:00Z"))
        );
        assert_eq!(
            usage.exhausted_until(timestamp("2030-01-04T00:00:00Z")),
            None
        );

        let usage: Usage = serde_json::from_str(RESPONSE).expect("valid response");
        assert_eq!(
            usage.exhausted_until(timestamp("2030-01-01T02:00:00Z")),
            None
        );
    }

    #[test]
    fn test_parse_error_does_not_quote_credentials() {
        let result = parse_credentials(br#"{"claudeAiOauth": "secret-token"}"#);
        let error = result.err().expect("parsing should fail");
        assert!(!format!("{error:?}").contains("secret-token"));
    }

    #[derive(Default)]
    struct FakeCredentialStore {
        files: HashMap<PathBuf, Vec<u8>>,
        keychain: Option<Vec<u8>>,
        config_directory: Option<PathBuf>,
    }

    impl CredentialStore for FakeCredentialStore {
        fn read_file<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<Option<Vec<u8>>>> {
            futures::future::ready(Ok(self.files.get(path).cloned())).boxed()
        }

        fn read_keychain(&self) -> BoxFuture<'_, Result<Option<Vec<u8>>>> {
            futures::future::ready(Ok(self.keychain.clone())).boxed()
        }

        fn custom_config_directory(&self) -> Option<PathBuf> {
            self.config_directory.clone().or_else(custom_config_directory)
        }
    }

    #[test]
    fn test_fetch_usage() {
        let request_count = Arc::new(AtomicUsize::new(0));
        let http_client = FakeHttpClient::create({
            let request_count = request_count.clone();
            move |request| {
                request_count.fetch_add(1, Ordering::SeqCst);
                async move {
                    assert_eq!(request.uri().to_string(), USAGE_URL);
                    assert_eq!(
                        request
                            .headers()
                            .get("Authorization")
                            .and_then(|value| value.to_str().ok()),
                        Some("Bearer test-token")
                    );
                    assert_eq!(
                        request
                            .headers()
                            .get("anthropic-beta")
                            .and_then(|value| value.to_str().ok()),
                        Some(OAUTH_BETA)
                    );
                    Ok(Response::builder().status(200).body(RESPONSE.into())?)
                }
            }
        });
        let now = timestamp("2030-01-01T00:00:00Z");
        let credentials = |expires_at: i64| {
            format!(
                r#"{{"claudeAiOauth": {{"accessToken": "test-token", "expiresAt": {expires_at}}}}}"#
            )
            .into_bytes()
        };
        let fetch = |store: &FakeCredentialStore| block_on(fetch_usage(store, &*http_client, now));

        let signed_out = fetch(&FakeCredentialStore::default());
        assert!(matches!(signed_out, Ok(None)));
        assert_eq!(request_count.load(Ordering::SeqCst), 0);

        let expired = fetch(&FakeCredentialStore {
            files: HashMap::from_iter([(
                credentials_path(),
                credentials(now.timestamp_millis() - 1),
            )]),
            keychain: None,
            config_directory: None,
        });
        assert!(expired.is_err());
        assert_eq!(request_count.load(Ordering::SeqCst), 0);

        for store in [
            FakeCredentialStore {
                files: HashMap::from_iter([(
                    credentials_path(),
                    credentials(now.timestamp_millis() + 1),
                )]),
                keychain: None,
                config_directory: None,
            },
            FakeCredentialStore {
                files: HashMap::default(),
                keychain: Some(credentials(now.timestamp_millis() + 1)),
                config_directory: None,
            },
            // Claude Code doesn't use the Keychain with another configuration
            // directory.
            FakeCredentialStore {
                files: HashMap::from_iter([(
                    PathBuf::from("/agents/claude").join(".credentials.json"),
                    credentials(now.timestamp_millis() + 1),
                )]),
                keychain: Some(
                    br#"{"claudeAiOauth": {"accessToken": "keychain-token"}}"#.to_vec(),
                ),
                config_directory: Some(PathBuf::from("/agents/claude")),
            },
        ] {
            let usage = fetch(&store).expect("fetch succeeds").expect("signed in");
            assert_eq!(
                usage
                    .five_hour
                    .as_ref()
                    .and_then(|window| window.utilization),
                Some(42.)
            );
        }
        assert_eq!(request_count.load(Ordering::SeqCst), 3);
    }
}
