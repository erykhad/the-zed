use std::{path::PathBuf, sync::Arc, time::Duration};

use acp_thread::{AcpThread, AcpThreadEvent, ProtocolErrorInfo};
use agent_client_protocol::v2::schema as acp;
use agent_servers::CLAUDE_AGENT_ID;
use anyhow::{Context as _, Result, anyhow, bail};
use chrono::{DateTime, TimeDelta, Utc};
use fs::Fs;
use futures::{AsyncReadExt as _, FutureExt as _, StreamExt as _, channel::mpsc};
use gpui::{App, Entity, Global, Role, Subscription, Task};
use http_client::{
    AsyncBody, HttpClient, HttpRequestExt as _, RedirectPolicy, Request, StatusCode,
};
use serde::Deserialize;
use settings::{Settings as _, SettingsStore};
use ui::{ProgressBar, Tooltip, prelude::*};
use workspace::{HideStatusItem, ItemHandle, StatusBarSettings, StatusItemView};

const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const OAUTH_BETA: &str = "oauth-2025-04-20";
// The endpoint is undocumented and so are its rate limits, so poll sparingly.
const REFRESH_INTERVAL: Duration = Duration::from_secs(5 * 60);
// Finished replies ask for an earlier refresh, but never more often than this.
const MIN_REFRESH_INTERVAL: Duration = Duration::from_secs(60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Where `claude-agent-acp` puts the Agent SDK's rate limit info in a usage update.
const RATE_LIMIT_META_KEY: &str = "_claude/rateLimit";

#[derive(Clone, Debug, Deserialize)]
struct UsageWindow {
    /// Percentage from 0 to 100.
    utilization: Option<f32>,
    resets_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct Usage {
    five_hour: Option<UsageWindow>,
    seven_day: Option<UsageWindow>,
    seven_day_opus: Option<UsageWindow>,
    seven_day_sonnet: Option<UsageWindow>,
}

struct Limit {
    name: &'static str,
    percent: f32,
    resets_at: Option<DateTime<Utc>>,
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
    fn has_reset(&self, now: DateTime<Utc>) -> bool {
        self.resets_at.is_some_and(|resets_at| resets_at <= now)
    }

    fn description(&self, now: DateTime<Utc>) -> String {
        if self.has_reset(now) {
            return format!("{}: reset, waiting for new data", self.name);
        }
        let used = format!("{}: {:.0}% used", self.name, self.percent);
        match self.resets_at {
            Some(resets_at) => {
                format!("{used}, resets in {}", format_duration(resets_at - now))
            }
            None => used,
        }
    }
}

impl Usage {
    fn limits(&self) -> impl Iterator<Item = Limit> {
        [
            Limit::new("5-hour session", self.five_hour.as_ref()),
            Limit::new("Weekly", self.seven_day.as_ref()),
            Limit::new("Weekly (Opus)", self.seven_day_opus.as_ref()),
            Limit::new("Weekly (Sonnet)", self.seven_day_sonnet.as_ref()),
        ]
        .into_iter()
        .flatten()
    }

    /// The percentage shown in the status bar: the 5-hour session if reported,
    /// otherwise the weekly limit.
    fn headline_percent(&self, now: DateTime<Utc>) -> Option<f32> {
        let limit = self.limits().next()?;
        (!limit.has_reset(now)).then_some(limit.percent)
    }
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum LimitKind {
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

#[derive(Clone, Debug)]
struct LiveUpdate {
    kind: LimitKind,
    window: UsageWindow,
}

impl LiveUpdate {
    /// Returns `None` if there's no percentage for a limit that we show.
    fn parse(value: &serde_json::Value) -> Option<Self> {
        let info = match RateLimitInfo::deserialize(value) {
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

impl Usage {
    fn apply_live_update(&mut self, update: &LiveUpdate, now: DateTime<Utc>) {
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
    fn exhausted_until(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.limits()
            .filter(|limit| limit.percent >= 100. && !limit.has_reset(now))
            .filter_map(|limit| limit.resets_at)
            .max()
    }
}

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

/// The message Claude Code sends itself when it continues after a usage limit.
pub const CONTINUE_AFTER_USAGE_LIMIT_PROMPT: &str = "Your claude.ai usage limit has reset. \
    Continue the task you were working on when the limit was reached; \
    do not repeat work that is already complete.";

/// Claude Code's message, if `error` is a claude.ai usage limit that stopped a turn.
pub fn usage_limit_message(error: &anyhow::Error) -> Option<SharedString> {
    let message = match ProtocolErrorInfo::from_error(error) {
        Some(protocol_error) => protocol_error.message.to_string(),
        None => error.root_cause().to_string(),
    };
    // claude-agent-acp fails the prompt with an internal error, and the ACP SDK
    // puts this in front of the message.
    let message = message.strip_prefix("Internal error: ").unwrap_or(&message);
    USAGE_LIMIT_MESSAGE_PREFIXES
        .iter()
        .any(|prefix| message.starts_with(prefix))
        .then(|| message.to_string().into())
}

/// When the usage limit that stopped `thread` resets, if Zed knows.
///
/// Claude Agent reports the time while a turn runs into the limit, but not
/// when a turn starts at it. The usage check in the status bar fills that
/// gap when it's turned on.
pub fn usage_limit_resets_at(
    thread: &AcpThread,
    now: DateTime<Utc>,
    cx: &App,
) -> Option<DateTime<Utc>> {
    let reported = thread
        .usage_meta()
        .and_then(|meta| meta.get(RATE_LIMIT_META_KEY))
        .and_then(rejected_until);
    let checked = cx
        .try_global::<GlobalClaudeUsageStore>()
        .and_then(|store| store.0.read(cx).usage.as_ref()?.exhausted_until(now));
    reported
        .into_iter()
        .chain(checked)
        .filter(|resets_at| *resets_at > now)
        .max()
}

fn rejected_until(value: &serde_json::Value) -> Option<DateTime<Utc>> {
    let info = RateLimitInfo::deserialize(value).ok()?;
    if info.status != Some(LimitStatus::Rejected) {
        return None;
    }
    DateTime::from_timestamp(info.resets_at?, 0)
}

/// The adapter reports no account ID, so accounts are told apart by email and
/// organization.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Account {
    email: String,
    organization: Option<String>,
}

impl Account {
    fn from_auth_status(status: &acp::AuthStatusResponse) -> Option<Self> {
        if !matches!(status.state, acp::AuthState::Authenticated) {
            return None;
        }
        let account = status
            .accounts
            .iter()
            .find(|account| account.active == Some(true))?;
        Some(Self {
            email: account.email.clone()?,
            organization: account.organization.clone(),
        })
    }
}

#[derive(Deserialize)]
struct ClaudeConfigFile {
    #[serde(rename = "oauthAccount")]
    oauth_account: Option<ConfigAccount>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConfigAccount {
    email_address: Option<String>,
    organization_name: Option<String>,
}

/// The account that the credentials we read belong to. Without it, usage still
/// works but live updates are ignored.
async fn load_account(fs: &dyn Fs) -> Option<Account> {
    let path = claude_config_path();
    if !fs.is_file(&path).await {
        return None;
    }
    let contents = match fs.load(&path).await {
        Ok(contents) => contents,
        Err(error) => {
            log::warn!("Couldn't read the Claude Code account: {error:#}");
            return None;
        }
    };
    let Ok(config) = serde_json::from_str::<ClaudeConfigFile>(&contents) else {
        // The parse error is left out because it can quote values from the file.
        log::warn!("Couldn't parse the Claude Code account");
        return None;
    };
    let account = config.oauth_account?;
    Some(Account {
        email: account.email_address?,
        organization: account.organization_name,
    })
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

fn credentials_path() -> PathBuf {
    custom_config_directory()
        .unwrap_or_else(|| util::paths::home_dir().join(".claude"))
        .join(".credentials.json")
}

fn claude_config_path() -> PathBuf {
    custom_config_directory()
        .unwrap_or_else(|| util::paths::home_dir().clone())
        .join(".claude.json")
}

#[cfg(target_os = "macos")]
async fn read_keychain_credentials() -> Result<Option<Vec<u8>>> {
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

/// Returns `None` when Claude Code isn't signed in with a Claude account.
async fn load_credentials(fs: &dyn Fs) -> Result<Option<OauthCredentials>> {
    #[cfg(target_os = "macos")]
    if !fs.is_fake()
        && custom_config_directory().is_none()
        && let Some(contents) = read_keychain_credentials().await?
    {
        return parse_credentials(&contents);
    }

    let path = credentials_path();
    if !fs.is_file(&path).await {
        return Ok(None);
    }
    let contents = fs
        .load(&path)
        .await
        .context("Couldn't read Claude Code credentials")?;
    parse_credentials(contents.as_bytes())
}

async fn fetch_usage(
    fs: Arc<dyn Fs>,
    http_client: Arc<dyn HttpClient>,
    now: DateTime<Utc>,
) -> Result<Option<Usage>> {
    let Some(credentials) = load_credentials(fs.as_ref()).await? else {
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

struct Refresh {
    account: Option<Account>,
    usage: Result<Option<Usage>>,
}

async fn refresh(fs: Arc<dyn Fs>, http_client: Arc<dyn HttpClient>, now: DateTime<Utc>) -> Refresh {
    Refresh {
        account: load_account(fs.as_ref()).await,
        usage: fetch_usage(fs, http_client, now).await,
    }
}

/// Feeds the usage store from Claude Agent threads.
pub fn init(cx: &mut App) {
    cx.observe_new(|thread: &mut AcpThread, _window, cx| {
        if thread.connection().agent_id().as_ref() != CLAUDE_AGENT_ID {
            return;
        }
        let mut last_rate_limit = None;
        cx.subscribe_self(move |thread: &mut AcpThread, event, cx| {
            let Some(store) = cx
                .try_global::<GlobalClaudeUsageStore>()
                .map(|global| global.0.clone())
            else {
                return;
            };
            match event {
                AcpThreadEvent::TokenUsageUpdated(_) => {
                    // The metadata can outlive the report that carried it, so
                    // only act when it changes.
                    let rate_limit = thread
                        .usage_meta()
                        .and_then(|meta| meta.get(RATE_LIMIT_META_KEY));
                    if rate_limit == last_rate_limit.as_ref() {
                        return;
                    }
                    last_rate_limit = rate_limit.cloned();
                    let Some(update) = rate_limit.and_then(LiveUpdate::parse) else {
                        return;
                    };
                    // Zed only knows a connection's account when the agent
                    // reports its auth status. Unverified updates are ignored.
                    let Some(account) = thread.connection().auth_status().and_then(|mut status| {
                        status.borrow().as_ref().and_then(Account::from_auth_status)
                    }) else {
                        return;
                    };
                    store.update(cx, |store, cx| {
                        store.apply_live_update(&account, update, cx)
                    });
                }
                AcpThreadEvent::Stopped { .. } | AcpThreadEvent::Error => {
                    store.update(cx, |store, _| store.request_refresh());
                }
                _ => {}
            }
        })
        .detach();
    })
    .detach();
}

/// Shared by all windows so that opening more of them doesn't send more requests.
struct ClaudeUsageStore {
    fs: Arc<dyn Fs>,
    account: Option<Account>,
    usage: Option<Usage>,
    error: Option<SharedString>,
    /// Kept so that a request already in flight can't overwrite newer figures.
    updates_since_request: Vec<LiveUpdate>,
    refresh_requests: Option<mpsc::Sender<()>>,
    refresh_task: Option<Task<()>>,
    _settings_subscription: Subscription,
}

struct GlobalClaudeUsageStore(Entity<ClaudeUsageStore>);

impl Global for GlobalClaudeUsageStore {}

impl ClaudeUsageStore {
    fn global(fs: Arc<dyn Fs>, cx: &mut App) -> Entity<Self> {
        if let Some(store) = cx.try_global::<GlobalClaudeUsageStore>() {
            return store.0.clone();
        }
        let store = cx.new(|cx| Self::new(fs, cx));
        cx.set_global(GlobalClaudeUsageStore(store.clone()));
        store
    }

    fn new(fs: Arc<dyn Fs>, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            fs,
            account: None,
            usage: None,
            error: None,
            updates_since_request: Vec::new(),
            refresh_requests: None,
            refresh_task: None,
            _settings_subscription: cx.observe_global::<SettingsStore>(Self::sync_with_settings),
        };
        this.sync_with_settings(cx);
        this
    }

    /// Hiding the indicator also stops all credential reads and requests.
    fn sync_with_settings(&mut self, cx: &mut Context<Self>) {
        if StatusBarSettings::get_global(cx).claude_usage_button {
            if self.refresh_task.is_none() {
                let (sender, receiver) = mpsc::channel(0);
                self.refresh_requests = Some(sender);
                self.refresh_task = Some(self.spawn_refresh_loop(receiver, cx));
            }
        } else if self.refresh_task.take().is_some() {
            self.refresh_requests = None;
            self.account = None;
            self.usage = None;
            self.error = None;
            self.updates_since_request.clear();
            cx.notify();
        }
    }

    fn spawn_refresh_loop(
        &self,
        mut requests: mpsc::Receiver<()>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let fs = self.fs.clone();
        let http_client = cx.http_client();
        cx.spawn(async move |this, cx| {
            loop {
                // The refresh about to start answers any requests made so far.
                while requests.try_recv().is_ok() {}
                if this
                    .update(cx, |this, _| this.updates_since_request.clear())
                    .is_err()
                {
                    break;
                }
                let result = cx
                    .background_spawn(refresh(fs.clone(), http_client.clone(), Utc::now()))
                    .await;
                let failed = result.usage.is_err();
                if this.update(cx, |this, cx| this.apply(result, cx)).is_err() {
                    break;
                }

                cx.background_executor().timer(MIN_REFRESH_INTERVAL).await;
                let mut interval = cx
                    .background_executor()
                    .timer(REFRESH_INTERVAL - MIN_REFRESH_INTERVAL)
                    .fuse();
                if failed {
                    // Back off for the full interval, whatever is requested.
                    interval.await;
                } else {
                    futures::select_biased! {
                        _ = requests.next() => {}
                        _ = interval => {}
                    }
                }
            }
        })
    }

    fn request_refresh(&mut self) {
        if let Some(requests) = &mut self.refresh_requests
            && let Err(error) = requests.try_send(())
            // A full channel means that a refresh is already requested.
            && !error.is_full()
        {
            log::warn!("Failed to request a Claude Code usage refresh: {error}");
        }
    }

    fn apply(&mut self, refresh: Refresh, cx: &mut Context<Self>) {
        if self.account != refresh.account {
            self.usage = None;
            self.updates_since_request.clear();
            self.account = refresh.account;
        }
        match refresh.usage {
            Ok(usage) => {
                if usage.is_none() {
                    self.updates_since_request.clear();
                }
                self.usage = usage;
                self.error = None;
            }
            Err(error) => {
                log::warn!("Failed to refresh Claude Code usage: {error:#}");
                self.error = Some(format!("{error:#}").into());
            }
        }
        let now = Utc::now();
        for update in std::mem::take(&mut self.updates_since_request) {
            self.usage
                .get_or_insert_default()
                .apply_live_update(&update, now);
        }
        cx.notify();
    }

    fn apply_live_update(&mut self, account: &Account, update: LiveUpdate, cx: &mut Context<Self>) {
        if self.refresh_task.is_none() || self.account.as_ref() != Some(account) {
            return;
        }
        self.usage
            .get_or_insert_default()
            .apply_live_update(&update, Utc::now());
        self.updates_since_request.push(update);
        cx.notify();
    }

    fn tooltip_lines(&self, now: DateTime<Utc>) -> Vec<SharedString> {
        let mut lines: Vec<SharedString> = self
            .usage
            .iter()
            .flat_map(Usage::limits)
            .map(|limit| limit.description(now).into())
            .collect();
        lines.extend(self.error.clone());
        lines
    }
}

fn format_duration(duration: TimeDelta) -> String {
    let days = duration.num_days();
    let hours = duration.num_hours() % 24;
    let minutes = duration.num_minutes() % 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else if minutes > 0 {
        format!("{minutes}m")
    } else {
        "less than 1m".to_string()
    }
}

pub struct ClaudeUsageIndicator {
    store: Entity<ClaudeUsageStore>,
    _store_subscription: Subscription,
}

impl ClaudeUsageIndicator {
    pub fn new(fs: Arc<dyn Fs>, cx: &mut Context<Self>) -> Self {
        let store = ClaudeUsageStore::global(fs, cx);
        Self {
            _store_subscription: cx.observe(&store, |_, _, cx| cx.notify()),
            store,
        }
    }
}

impl Render for ClaudeUsageIndicator {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.store.read(cx);
        let has_nothing_to_show = store.error.is_none()
            && store
                .usage
                .as_ref()
                .is_none_or(|usage| usage.limits().next().is_none());
        if !StatusBarSettings::get_global(cx).claude_usage_button || has_nothing_to_show {
            return div().hidden().into_any_element();
        }

        let now = Utc::now();
        let percent = store
            .usage
            .as_ref()
            .and_then(|usage| usage.headline_percent(now));
        let is_stale = store.error.is_some();
        let label = percent.map_or_else(|| "—".to_string(), |percent| format!("{percent:.0}%"));
        let accessibility_label =
            format!("Claude Code usage. {}", store.tooltip_lines(now).join(". "));

        let colors = cx.theme().colors();
        let status = cx.theme().status();
        let bar_color = match percent {
            _ if is_stale => colors.text_muted,
            Some(percent) if percent >= 90. => status.error,
            Some(percent) if percent >= 75. => status.warning,
            _ => status.info,
        };
        let bar_background = colors.border_variant;
        let progress_bar = percent.map(|percent| {
            div().w_10().child(
                ProgressBar::new("claude-usage-progress", percent, 100., cx)
                    .fg_color(bar_color)
                    .bg_color(bar_background),
            )
        });

        let store = self.store.clone();
        h_flex()
            .id("claude-usage-indicator")
            .role(Role::Meter)
            .aria_label(accessibility_label)
            .gap_1()
            .px_1()
            .child(
                Icon::new(IconName::AiClaude)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .children(progress_bar)
            .child(Label::new(label).size(LabelSize::Small).color(Color::Muted))
            .tooltip(Tooltip::element(move |_window, cx| {
                v_flex()
                    .gap_1()
                    .child(Label::new("Claude Code Usage"))
                    .children(
                        store
                            .read(cx)
                            .tooltip_lines(Utc::now())
                            .into_iter()
                            .map(|line| {
                                Label::new(line).size(LabelSize::Small).color(Color::Muted)
                            }),
                    )
                    .into_any_element()
            }))
            .into_any_element()
    }
}

impl StatusItemView for ClaudeUsageIndicator {
    fn set_active_pane_item(
        &mut self,
        _active_pane_item: Option<&dyn ItemHandle>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        Some(HideStatusItem::new(|settings| {
            settings
                .status_bar
                .get_or_insert_default()
                .claude_usage_button = Some(false);
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::FakeFs;
    use gpui::TestAppContext;
    use http_client::{FakeHttpClient, Response};
    use std::sync::atomic::{AtomicUsize, Ordering};

    const RESPONSE: &str = r#"{
        "five_hour": {"utilization": 42.0, "resets_at": "2030-01-01T05:00:00.123456+00:00"},
        "seven_day": {"utilization": 12.5, "resets_at": null},
        "seven_day_opus": null,
        "seven_day_sonnet": {"utilization": null, "resets_at": null},
        "extra_usage": {"is_enabled": false}
    }"#;

    fn timestamp(text: &str) -> DateTime<Utc> {
        text.parse().expect("valid timestamp")
    }

    #[test]
    fn test_usage_limits() {
        let usage: Usage = serde_json::from_str(RESPONSE).expect("valid response");
        let now = timestamp("2030-01-01T02:47:00Z");

        let descriptions: Vec<_> = usage.limits().map(|limit| limit.description(now)).collect();
        assert_eq!(
            descriptions,
            [
                "5-hour session: 42% used, resets in 2h 13m",
                "Weekly: 12% used",
            ]
        );
        assert_eq!(usage.headline_percent(now), Some(42.));
        assert_eq!(
            usage.headline_percent(timestamp("2030-01-01T06:00:00Z")),
            None
        );
    }

    #[test]
    fn test_format_duration() {
        assert_eq!(format_duration(TimeDelta::seconds(30)), "less than 1m");
        assert_eq!(format_duration(TimeDelta::minutes(59)), "59m");
        assert_eq!(format_duration(TimeDelta::minutes(61)), "1h 1m");
        assert_eq!(format_duration(TimeDelta::hours(76)), "3d 4h");
    }

    #[test]
    fn test_parse_error_does_not_quote_credentials() {
        let result = parse_credentials(br#"{"claudeAiOauth": "secret-token"}"#);
        let error = result.err().expect("parsing should fail");
        assert!(!format!("{error:?}").contains("secret-token"));
    }

    fn account(email: &str) -> Account {
        Account {
            email: email.into(),
            organization: Some("Organization".into()),
        }
    }

    fn live_update(utilization: f32) -> LiveUpdate {
        LiveUpdate::parse(&serde_json::json!({
            "status": "allowed",
            "rateLimitType": "five_hour",
            "utilization": utilization,
        }))
        .expect("valid rate limit info")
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
        assert!(matches!(update.kind, LimitKind::SevenDay));
        assert_eq!(update.window.utilization, Some(50.));
        assert_eq!(
            update.window.resets_at,
            Some(timestamp("2030-01-01T05:00:00Z"))
        );

        for ignored in [
            serde_json::json!({"status": "allowed", "rateLimitType": "five_hour"}),
            serde_json::json!({"status": "allowed", "utilization": 0.5}),
            serde_json::json!({"rateLimitType": "overage", "utilization": 0.5}),
        ] {
            assert!(LiveUpdate::parse(&ignored).is_none(), "{ignored}");
        }
    }

    #[test]
    fn test_usage_limit_message() {
        let limit = "You've hit your limit · resets 3pm (Europe/Warsaw)";
        let data = serde_json::json!({"errorKind": "rate_limit"});
        for error in [
            anyhow!(
                agent_client_protocol::Error::new(-32603, format!("Internal error: {limit}"))
                    .data(data.clone())
            ),
            anyhow!(acp::Error::new(-32603, format!("Internal error: {limit}")).data(data)),
            anyhow!(limit.to_string()),
        ] {
            let error = error.context("Sending prompt");
            assert_eq!(usage_limit_message(&error).as_deref(), Some(limit));
        }

        for other in [
            anyhow!(agent_client_protocol::Error::new(
                -32603,
                "Internal error: Claude is temporarily overloaded."
            )),
            anyhow!("Something else. You've hit your limit"),
        ] {
            assert_eq!(usage_limit_message(&other), None);
        }
    }

    #[test]
    fn test_rejected_until() {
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
    fn test_account_from_auth_status() {
        let status = |state, active| {
            acp::AuthStatusResponse::new(state).accounts(vec![
                acp::AuthAccount::new("Claude Max")
                    .active(active)
                    .email("user@example.com".to_string())
                    .organization("Organization".to_string()),
            ])
        };
        assert_eq!(
            Account::from_auth_status(&status(acp::AuthState::Authenticated, true)),
            Some(account("user@example.com"))
        );
        assert_eq!(
            Account::from_auth_status(&status(acp::AuthState::Authenticated, false)),
            None
        );
        assert_eq!(
            Account::from_auth_status(&status(acp::AuthState::Unauthenticated, true)),
            None
        );
    }

    #[gpui::test]
    async fn test_store_refreshes_and_live_updates(cx: &mut TestAppContext) {
        let fs = FakeFs::new(cx.executor());
        let credentials = credentials_path();
        let directory = credentials.parent().expect("credentials have a parent");
        fs.create_dir(directory).await.expect("create directory");
        fs.write(
            &credentials,
            br#"{"claudeAiOauth": {"accessToken": "test-token"}}"#,
        )
        .await
        .expect("write credentials");
        let config = claude_config_path();
        let config_directory = config.parent().expect("config has a parent");
        fs.create_dir(config_directory)
            .await
            .expect("create directory");
        fs.write(
            &config,
            br#"{"oauthAccount": {"emailAddress": "user@example.com", "organizationName": "Organization"}}"#,
        )
        .await
        .expect("write config");

        let request_count = Arc::new(AtomicUsize::new(0));
        let http_client = FakeHttpClient::create({
            let request_count = request_count.clone();
            move |_| {
                request_count.fetch_add(1, Ordering::SeqCst);
                async move { Ok(Response::builder().status(200).body(RESPONSE.into())?) }
            }
        });
        let store = cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            cx.set_http_client(http_client);
            ClaudeUsageStore::global(fs.clone(), cx)
        });
        let requests = || request_count.load(Ordering::SeqCst);
        let five_hour = |cx: &mut TestAppContext| {
            store.read_with(cx, |store, _| {
                store.usage.as_ref()?.five_hour.as_ref()?.utilization
            })
        };
        cx.run_until_parked();
        assert_eq!(requests(), 1);

        // A request made too soon is delayed rather than dropped.
        store.update(cx, |store, _| {
            store.request_refresh();
            store.request_refresh();
        });
        cx.run_until_parked();
        assert_eq!(requests(), 1);
        cx.executor().advance_clock(MIN_REFRESH_INTERVAL);
        cx.run_until_parked();
        assert_eq!(requests(), 2);

        // Without requests, the regular interval applies.
        cx.executor().advance_clock(MIN_REFRESH_INTERVAL);
        cx.run_until_parked();
        assert_eq!(requests(), 2);
        cx.executor()
            .advance_clock(REFRESH_INTERVAL - MIN_REFRESH_INTERVAL);
        cx.run_until_parked();
        assert_eq!(requests(), 3);

        store.update(cx, |store, cx| {
            store.apply_live_update(&account("other@example.com"), live_update(0.9), cx)
        });
        assert_eq!(five_hour(cx), Some(42.));
        store.update(cx, |store, cx| {
            store.apply_live_update(&account("user@example.com"), live_update(0.5), cx)
        });
        assert_eq!(five_hour(cx), Some(50.));

        // An older response arriving after a live update doesn't undo it.
        let usage: Usage = serde_json::from_str(RESPONSE).expect("valid response");
        store.update(cx, |store, cx| {
            store.apply(
                Refresh {
                    account: Some(account("user@example.com")),
                    usage: Ok(Some(usage)),
                },
                cx,
            )
        });
        assert_eq!(five_hour(cx), Some(50.));

        // Another account's figures are never carried over, even on failure.
        store.update(cx, |store, cx| {
            store.apply(
                Refresh {
                    account: Some(account("other@example.com")),
                    usage: Err(anyhow!("offline")),
                },
                cx,
            )
        });
        assert_eq!(five_hour(cx), None);
    }

    #[gpui::test]
    async fn test_fetch_usage(cx: &mut TestAppContext) {
        let fs = FakeFs::new(cx.executor());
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
                    Ok(Response::builder().status(200).body(RESPONSE.into())?)
                }
            }
        });
        let now = timestamp("2030-01-01T00:00:00Z");

        let signed_out = fetch_usage(fs.clone(), http_client.clone(), now).await;
        assert!(matches!(signed_out, Ok(None)));
        assert_eq!(request_count.load(Ordering::SeqCst), 0);

        let path = credentials_path();
        let directory = path.parent().expect("credentials have a parent directory");
        fs.create_dir(directory).await.expect("create directory");
        let credentials = |expires_at: i64| {
            format!(
                r#"{{"claudeAiOauth": {{"accessToken": "test-token", "expiresAt": {expires_at}}}}}"#
            )
            .into_bytes()
        };

        fs.write(&path, &credentials(now.timestamp_millis() - 1))
            .await
            .expect("write credentials");
        let expired = fetch_usage(fs.clone(), http_client.clone(), now).await;
        assert!(expired.is_err());
        assert_eq!(request_count.load(Ordering::SeqCst), 0);

        fs.write(&path, &credentials(now.timestamp_millis() + 1))
            .await
            .expect("write credentials");
        let usage = fetch_usage(fs.clone(), http_client.clone(), now)
            .await
            .expect("fetch succeeds")
            .expect("signed in");
        assert_eq!(usage.headline_percent(now), Some(42.));
        assert_eq!(request_count.load(Ordering::SeqCst), 1);
    }
}
