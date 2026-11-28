use anyhow::{Context as _, Result};
use client::Client;
use futures_lite::StreamExt;
use github_releases::{GithubRelease, get_release_by_tag_name, latest_github_release};
use gpui::{
    App, AppContext as _, AsyncApp, Context, Entity, EventEmitter, Global, Task, Window, actions,
};
use http_client::HttpClientWithUrl;
use paths::remote_servers_dir;
use release_channel::{AppCommitSha, ReleaseChannel};
use semver::Version;
use settings::{RegisterSetting, Settings, SettingsStore};
use smol::fs::File;
use std::{
    env,
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};
use workspace::Workspace;

const POLL_INTERVAL: Duration = Duration::from_secs(60 * 60);
const NIGHTLY_POLL_INTERVAL: Duration = Duration::from_secs(15 * 60);
const REMOTE_SERVER_CACHE_LIMIT: usize = 5;

/// The GitHub repository (`owner/name`) whose releases this build is delivered through.
/// The fork release workflow sets `ZED_RELEASES_REPOSITORY` at build time.
const RELEASES_REPOSITORY: &str = match option_env!("ZED_RELEASES_REPOSITORY") {
    Some(repository) => repository,
    None => "erykhad/the-zed",
};

/// Separates the version from the abbreviated commit SHA in release tags,
/// e.g. `v1.32.0-g9218db0`. The `g` keeps the semver pre-release identifier
/// valid even when the SHA happens to be all digits.
const RELEASE_TAG_COMMIT_SEPARATOR: &str = "-g";

actions!(
    auto_update,
    [
        /// Checks for available updates.
        Check,
        /// Dismisses the update error message.
        DismissMessage,
        /// Opens the release notes for the current version in a browser.
        ViewReleaseNotes,
    ]
);

#[derive(Clone, Debug)]
pub enum AutoUpdateStatus {
    Idle,
    Checking,
    /// A newer release exists. Updates are not downloaded or installed.
    Available {
        version: Version,
        /// The release's GitHub page, where its installers can be downloaded.
        release_url: String,
    },
    Errored {
        error: Arc<anyhow::Error>,
    },
}

impl PartialEq for AutoUpdateStatus {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (AutoUpdateStatus::Idle, AutoUpdateStatus::Idle) => true,
            (AutoUpdateStatus::Checking, AutoUpdateStatus::Checking) => true,
            (
                AutoUpdateStatus::Available { version: v1, .. },
                AutoUpdateStatus::Available { version: v2, .. },
            ) => v1 == v2,
            (AutoUpdateStatus::Errored { error: e1 }, AutoUpdateStatus::Errored { error: e2 }) => {
                e1.to_string() == e2.to_string()
            }
            _ => false,
        }
    }
}

pub enum AutoUpdateEvent {
    /// A manual check received a release response and found no newer version.
    UpToDate,
}

pub struct AutoUpdater {
    status: AutoUpdateStatus,
    current_version: Version,
    client: Arc<Client>,
    pending_poll: Option<Task<Option<()>>>,
    update_check_type: UpdateCheckType,
    _wake_subscription: gpui::Subscription,
    dismissed_status: Option<AutoUpdateStatus>,
}

#[derive(Clone, Debug)]
pub struct ReleaseAsset {
    pub version: String,
    pub url: String,
}

#[derive(Clone, Copy, Debug, RegisterSetting)]
struct AutoUpdateSetting(bool);

/// Whether or not to automatically check for updates.
///
/// Default: true
impl Settings for AutoUpdateSetting {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        Self(content.auto_update.unwrap())
    }
}

#[derive(Default)]
struct GlobalAutoUpdate(Option<Entity<AutoUpdater>>);

impl Global for GlobalAutoUpdate {}

pub fn init(client: Arc<Client>, cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _window, _cx| {
        workspace.register_action(|_, action, window, cx| check(action, window, cx));

        workspace.register_action(|_, action, _, cx| {
            view_release_notes(action, cx);
        });
    })
    .detach();

    let version = release_channel::AppVersion::global(cx);
    let auto_updater = cx.new(|cx| {
        let updater = AutoUpdater::new(version, client, cx);

        let poll_for_updates = ReleaseChannel::try_global(cx)
            .map(|channel| channel.poll_for_updates())
            .unwrap_or(false);

        if option_env!("ZED_UPDATE_EXPLANATION").is_none()
            && env::var("ZED_UPDATE_EXPLANATION").is_err()
            && poll_for_updates
        {
            let mut update_subscription = AutoUpdateSetting::get_global(cx)
                .0
                .then(|| updater.start_polling(cx));

            cx.observe_global::<SettingsStore>(move |updater: &mut AutoUpdater, cx| {
                if AutoUpdateSetting::get_global(cx).0 {
                    if update_subscription.is_none() {
                        update_subscription = Some(updater.start_polling(cx))
                    }
                } else {
                    update_subscription.take();
                }
            })
            .detach();
        }

        updater
    });
    cx.set_global(GlobalAutoUpdate(Some(auto_updater)));
}

pub fn check(_: &Check, window: &mut Window, cx: &mut App) {
    if let Some(message) = option_env!("ZED_UPDATE_EXPLANATION")
        .map(ToOwned::to_owned)
        .or_else(|| env::var("ZED_UPDATE_EXPLANATION").ok())
    {
        drop(window.prompt(
            gpui::PromptLevel::Info,
            "Zed was installed via a package manager.",
            Some(&message),
            &["OK"],
            cx,
        ));
        return;
    }

    if !ReleaseChannel::try_global(cx)
        .map(|channel| channel.poll_for_updates())
        .unwrap_or(false)
    {
        return;
    }

    if let Some(updater) = AutoUpdater::get(cx) {
        updater.update(cx, |updater, cx| updater.poll(UpdateCheckType::Manual, cx));
    } else {
        drop(window.prompt(
            gpui::PromptLevel::Info,
            "Could not check for updates",
            Some("Auto-updates disabled for non-bundled app."),
            &["OK"],
            cx,
        ));
    }
}

pub fn release_notes_url(cx: &mut App) -> Option<String> {
    let release_channel = ReleaseChannel::try_global(cx)?;
    let url = match release_channel {
        ReleaseChannel::Stable | ReleaseChannel::Preview => {
            let current_version = AutoUpdater::get(cx)?.read(cx).current_version.clone();
            match AppCommitSha::try_global(cx) {
                Some(commit_sha) => release_page_url(&release_tag(&current_version, &commit_sha)),
                None => releases_url(),
            }
        }
        ReleaseChannel::Nightly | ReleaseChannel::Dev => {
            format!("https://github.com/{RELEASES_REPOSITORY}/commits/main/")
        }
    };
    Some(url)
}

fn releases_url() -> String {
    format!("https://github.com/{RELEASES_REPOSITORY}/releases")
}

fn release_page_url(tag: &str) -> String {
    format!("https://github.com/{RELEASES_REPOSITORY}/releases/tag/{tag}")
}

/// The tag of the release built from `commit_sha`, matching the fork release workflow.
fn release_tag(version: &Version, commit_sha: &AppCommitSha) -> String {
    format!(
        "v{}.{}.{}{RELEASE_TAG_COMMIT_SEPARATOR}{}",
        version.major,
        version.minor,
        version.patch,
        commit_sha.short()
    )
}

fn release_tag_commit(tag: &str) -> Option<&str> {
    tag.rsplit_once(RELEASE_TAG_COMMIT_SEPARATOR)
        .map(|(_, commit)| commit)
}

fn release_tag_version(tag: &str) -> Result<Version> {
    tag.strip_prefix('v')
        .unwrap_or(tag)
        .parse()
        .with_context(|| format!("release tag {tag:?} is not a version"))
}

/// Matches the file names produced by the `script/bundle-*` scripts.
fn release_asset_name(asset: &str, os: &str, arch: &str) -> String {
    let extension = if os == "windows" { "zip" } else { "gz" };
    format!("{asset}-{os}-{arch}.{extension}")
}

pub fn view_release_notes(_: &ViewReleaseNotes, cx: &mut App) -> Option<()> {
    let url = release_notes_url(cx)?;
    cx.open_url(&url);
    None
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum UpdateCheckType {
    Automatic,
    Manual,
}

impl UpdateCheckType {
    pub fn is_manual(self) -> bool {
        self == Self::Manual
    }
}

impl EventEmitter<AutoUpdateEvent> for AutoUpdater {}

impl AutoUpdater {
    pub fn get(cx: &mut App) -> Option<Entity<Self>> {
        cx.default_global::<GlobalAutoUpdate>().0.clone()
    }

    fn new(current_version: Version, client: Arc<Client>, cx: &mut Context<Self>) -> Self {
        // A check that was in flight when the machine went to sleep is almost
        // certainly riding a TCP connection that silently died during suspend,
        // so it would otherwise appear to stall indefinitely.
        let wake_subscription = cx.on_system_wake({
            let this = cx.entity().downgrade();
            move |cx| {
                this.update(cx, |this, cx| this.restart_after_wake(cx)).ok();
            }
        });

        Self {
            status: AutoUpdateStatus::Idle,
            current_version,
            client,
            pending_poll: None,
            update_check_type: UpdateCheckType::Automatic,
            _wake_subscription: wake_subscription,
            dismissed_status: None,
        }
    }

    fn restart_after_wake(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.status, AutoUpdateStatus::Checking) {
            return;
        }

        let check_type = self.update_check_type;
        self.pending_poll.take();
        self.status = AutoUpdateStatus::Idle;
        self.poll(check_type, cx);
    }

    pub fn start_polling(&self, cx: &mut Context<Self>) -> Task<Result<()>> {
        let poll_interval =
            ReleaseChannel::try_global(cx).map_or(POLL_INTERVAL, |channel| match channel {
                ReleaseChannel::Nightly => NIGHTLY_POLL_INTERVAL,
                _ => POLL_INTERVAL,
            });

        cx.spawn(async move |this, cx| {
            loop {
                this.update(cx, |this, cx| this.poll(UpdateCheckType::Automatic, cx))?;
                cx.background_executor().timer(poll_interval).await;
            }
        })
    }

    pub fn update_check_type(&self) -> UpdateCheckType {
        self.update_check_type
    }

    pub fn poll(&mut self, check_type: UpdateCheckType, cx: &mut Context<Self>) {
        if check_type.is_manual() {
            self.dismissed_status = None;
        }
        if self.pending_poll.is_some() {
            if self.update_check_type == UpdateCheckType::Automatic {
                self.update_check_type = check_type;
                cx.notify();
            }
            return;
        }
        self.update_check_type = check_type;

        cx.notify();

        self.pending_poll = Some(cx.spawn(async move |this, cx| {
            let result = Self::update(this.upgrade()?, cx).await;
            this.update(cx, |this, cx| {
                this.pending_poll = None;
                if let Err(error) = result {
                    this.status = match check_type {
                        // Be quiet if the check was automated (e.g. when offline)
                        UpdateCheckType::Automatic => {
                            log::info!("auto-update check failed: error:{:?}", error);
                            AutoUpdateStatus::Idle
                        }
                        UpdateCheckType::Manual => {
                            log::error!("auto-update failed: error:{:?}", error);
                            AutoUpdateStatus::Errored {
                                error: Arc::new(error),
                            }
                        }
                    };

                    cx.notify();
                }
            })
            .ok()
        }));
    }

    pub fn current_version(&self) -> Version {
        self.current_version.clone()
    }

    pub fn status(&self) -> AutoUpdateStatus {
        self.status.clone()
    }

    pub fn dismissed_status(&self) -> Option<AutoUpdateStatus> {
        self.dismissed_status.clone()
    }

    pub fn dismiss_status(&mut self, status: AutoUpdateStatus, cx: &mut Context<Self>) {
        self.dismissed_status = Some(status);
        cx.notify();
    }

    pub fn dismiss(&mut self, cx: &mut Context<Self>) -> bool {
        if let AutoUpdateStatus::Idle = self.status {
            return false;
        }
        self.status = AutoUpdateStatus::Idle;
        cx.notify();
        true
    }

    // If you are packaging Zed and need to override the place it downloads SSH remotes from,
    // you can override this function. You should also update get_remote_server_release_url to return
    // Ok(None).
    pub async fn download_remote_server_release(
        release_channel: ReleaseChannel,
        version: Option<Version>,
        os: &str,
        arch: &str,
        set_status: impl Fn(&str, &mut AsyncApp) + Send + 'static,
        cx: &mut AsyncApp,
    ) -> Result<PathBuf> {
        let this = cx.update(|cx| {
            cx.default_global::<GlobalAutoUpdate>()
                .0
                .clone()
                .context("auto-update not initialized")
        })?;

        set_status("Fetching remote server release", cx);
        let release =
            Self::get_release_asset(&this, version, "zed-remote-server", os, arch, cx).await?;

        let servers_dir = paths::remote_servers_dir();
        let channel_dir = servers_dir.join(release_channel.dev_name());
        let platform_dir = channel_dir.join(format!("{}-{}", os, arch));
        let version_path = platform_dir.join(format!("{}.gz", release.version));
        smol::fs::create_dir_all(&platform_dir).await.ok();

        let client = this.read_with(cx, |this, _| this.client.http_client());

        if smol::fs::metadata(&version_path).await.is_err() {
            log::info!(
                "downloading zed-remote-server {os} {arch} version {}",
                release.version
            );
            set_status("Downloading remote server", cx);
            download_remote_server_binary(&version_path, release, client).await?;
        }

        if let Err(error) =
            cleanup_remote_server_cache(&platform_dir, &version_path, REMOTE_SERVER_CACHE_LIMIT)
                .await
        {
            log::warn!(
                "Failed to clean up remote server cache in {:?}: {error:#}",
                platform_dir
            );
        }

        Ok(version_path)
    }

    pub async fn get_remote_server_release_url(
        version: Option<Version>,
        os: &str,
        arch: &str,
        cx: &mut AsyncApp,
    ) -> Result<Option<String>> {
        let this = cx.update(|cx| {
            cx.default_global::<GlobalAutoUpdate>()
                .0
                .clone()
                .context("auto-update not initialized")
        })?;

        let release =
            Self::get_release_asset(&this, version, "zed-remote-server", os, arch, cx).await?;

        Ok(Some(release.url))
    }

    async fn get_release_asset(
        this: &Entity<Self>,
        version: Option<Version>,
        asset: &str,
        os: &str,
        arch: &str,
        cx: &mut AsyncApp,
    ) -> Result<ReleaseAsset> {
        let http_client = this.read_with(cx, |this, _| this.client.http_client());

        let release: GithubRelease = match version {
            Some(version) => {
                // A remote server must come from the exact same build as this client,
                // so look up the release by this build's commit rather than its version.
                let commit_sha = cx
                    .update(|cx| AppCommitSha::try_global(cx))
                    .context("this build has no commit SHA, so its release cannot be found")?;
                let tag = release_tag(&version, &commit_sha);
                get_release_by_tag_name(RELEASES_REPOSITORY, &tag, http_client)
                    .await
                    .with_context(|| format!("fetching release {tag} from {RELEASES_REPOSITORY}"))?
            }
            None => latest_github_release(RELEASES_REPOSITORY, true, false, http_client)
                .await
                .with_context(|| format!("fetching latest release from {RELEASES_REPOSITORY}"))?,
        };

        let asset_name = release_asset_name(asset, os, arch);
        let release_asset = release
            .assets
            .iter()
            .find(|release_asset| release_asset.name == asset_name)
            .with_context(|| {
                format!(
                    "release {} has no {asset_name}; the release workflow may not build this platform",
                    release.tag_name
                )
            })?;

        Ok(ReleaseAsset {
            version: release
                .tag_name
                .strip_prefix('v')
                .unwrap_or(&release.tag_name)
                .to_string(),
            url: release_asset.browser_download_url.clone(),
        })
    }

    async fn update(this: Entity<Self>, cx: &mut AsyncApp) -> Result<()> {
        let (installed_version, http_client) = this.read_with(cx, |this, _| {
            (this.current_version.clone(), this.client.http_client())
        });

        this.update(cx, |this, cx| {
            this.status = AutoUpdateStatus::Checking;
            log::info!("Auto Update: checking for updates");
            cx.notify();
        });

        let release = latest_github_release(RELEASES_REPOSITORY, true, false, http_client)
            .await
            .with_context(|| format!("fetching latest release from {RELEASES_REPOSITORY}"))?;
        let app_commit_sha = cx.update(|cx| AppCommitSha::try_global(cx));
        let newer_version = Self::check_if_release_is_newer(
            app_commit_sha.as_ref(),
            installed_version,
            &release.tag_name,
        )?;

        let Some(newer_version) = newer_version else {
            this.update(cx, |this, cx| {
                if this.update_check_type.is_manual() {
                    cx.emit(AutoUpdateEvent::UpToDate);
                }
                this.status = AutoUpdateStatus::Idle;
                cx.notify();
            });
            return Ok(());
        };

        this.update(cx, |this, cx| {
            this.status = AutoUpdateStatus::Available {
                version: newer_version,
                release_url: release_page_url(&release.tag_name),
            };
            cx.notify();
        });
        Ok(())
    }

    /// Several fork builds can share one Cargo version, so a release is identified
    /// by the commit in its tag. Any release built from a different commit than the
    /// installed one counts as newer.
    fn check_if_release_is_newer(
        app_commit_sha: Option<&AppCommitSha>,
        installed_version: Version,
        release_tag: &str,
    ) -> Result<Option<Version>> {
        let release_version = release_tag_version(release_tag)?;

        let is_newer = match (app_commit_sha, release_tag_commit(release_tag)) {
            (Some(app_commit_sha), Some(release_commit)) => {
                app_commit_sha.short() != release_commit
            }
            _ => {
                let release_numbers = (
                    release_version.major,
                    release_version.minor,
                    release_version.patch,
                );
                let installed_numbers = (
                    installed_version.major,
                    installed_version.minor,
                    installed_version.patch,
                );
                release_numbers > installed_numbers
            }
        };

        Ok(is_newer.then_some(release_version))
    }
}

async fn download_remote_server_binary(
    target_path: &PathBuf,
    release: ReleaseAsset,
    client: Arc<HttpClientWithUrl>,
) -> Result<()> {
    let temp = tempfile::Builder::new().tempfile_in(remote_servers_dir())?;
    let mut temp_file = File::create(&temp).await?;

    let mut response = client.get(&release.url, Default::default(), true).await?;
    anyhow::ensure!(
        response.status().is_success(),
        "failed to download remote server release: {:?}",
        response.status()
    );
    smol::io::copy(response.body_mut(), &mut temp_file).await?;
    smol::fs::rename(&temp, &target_path).await?;

    Ok(())
}

async fn cleanup_remote_server_cache(
    platform_dir: &Path,
    keep_path: &Path,
    limit: usize,
) -> Result<()> {
    if limit == 0 {
        return Ok(());
    }

    let mut entries = smol::fs::read_dir(platform_dir).await?;
    let now = SystemTime::now();
    let mut candidates = Vec::new();

    while let Some(entry) = entries.next().await {
        let entry = entry?;
        let path = entry.path();
        if path.extension() != Some(OsStr::new("gz")) {
            continue;
        }

        let mtime = if path == keep_path {
            now
        } else {
            smol::fs::metadata(&path)
                .await
                .and_then(|metadata| metadata.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH)
        };

        candidates.push((path, mtime));
    }

    if candidates.len() <= limit {
        return Ok(());
    }

    candidates.sort_by(|(path_a, time_a), (path_b, time_b)| {
        time_b.cmp(time_a).then_with(|| path_a.cmp(path_b))
    });

    for (index, (path, _)) in candidates.into_iter().enumerate() {
        if index < limit || path == keep_path {
            continue;
        }

        if let Err(error) = smol::fs::remove_file(&path).await {
            log::warn!(
                "Failed to remove old remote server archive {:?}: {}",
                path,
                error
            );
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use client::Client;
    use gpui::TestAppContext;
    use http_client::{FakeHttpClient, Response};
    use settings::default_settings;
    use std::sync::{
        Arc,
        atomic::{self, AtomicBool},
    };

    #[ctor::ctor(unsafe)]
    fn init_logger() {
        zlog::init_test();
    }

    use super::*;

    #[gpui::test]
    fn test_auto_update_defaults_to_true(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let mut store = SettingsStore::new(cx, &settings::default_settings());
            store
                .set_default_settings(&default_settings(), cx)
                .expect("Unable to set default settings");
            store
                .set_user_settings("{}", cx)
                .expect("Unable to set user settings");
            cx.set_global(store);
            assert!(AutoUpdateSetting::get_global(cx).0);
        });
    }

    #[gpui::test]
    async fn test_auto_update_reports_available_version(cx: &mut TestAppContext) {
        cx.background_executor.allow_parking();
        zlog::init_test();
        let release_available = Arc::new(AtomicBool::new(false));

        cx.update(|cx| {
            settings::init(cx);

            let current_version = semver::Version::new(0, 100, 0);
            release_channel::init_test(current_version, ReleaseChannel::Stable, cx);
            AppCommitSha::set_global(AppCommitSha::new("aaaaaaa1111111".to_string()), cx);

            let release_available = Arc::clone(&release_available);
            let fake_client_http = FakeHttpClient::create(move |req| {
                let release_available = release_available.load(atomic::Ordering::Relaxed);
                async move {
                    let releases_path = format!("/repos/{RELEASES_REPOSITORY}/releases");
                    let (status, body) = if req.uri().path() == releases_path {
                        let tag = if release_available {
                            "v0.100.0-gbbbbbbb"
                        } else {
                            "v0.100.0-gaaaaaaa"
                        };
                        (200, releases_response(tag))
                    } else {
                        (404, String::new())
                    };
                    Ok(Response::builder().status(status).body(body.into())?)
                }
            });
            let client = Client::new(fake_client_http, cx);
            crate::init(client, cx);
        });

        let auto_updater = cx.update(|cx| AutoUpdater::get(cx).expect("auto updater should exist"));

        cx.background_executor.run_until_parked();

        auto_updater.read_with(cx, |updater, _| {
            assert_eq!(updater.status(), AutoUpdateStatus::Idle);
            assert_eq!(updater.current_version(), semver::Version::new(0, 100, 0));
        });

        release_available.store(true, atomic::Ordering::SeqCst);
        cx.background_executor.advance_clock(POLL_INTERVAL);
        cx.background_executor.run_until_parked();

        loop {
            cx.background_executor.timer(Duration::from_millis(0)).await;
            cx.run_until_parked();
            let status = auto_updater.read_with(cx, |updater, _| updater.status());
            if !matches!(status, AutoUpdateStatus::Idle | AutoUpdateStatus::Checking) {
                break;
            }
        }
        let status = auto_updater.read_with(cx, |updater, _| updater.status());
        let AutoUpdateStatus::Available {
            version,
            release_url,
        } = status
        else {
            panic!("expected an available update, got {status:?}");
        };
        assert_eq!(version.to_string(), "0.100.0-gbbbbbbb");
        assert_eq!(
            release_url,
            format!("https://github.com/{RELEASES_REPOSITORY}/releases/tag/v0.100.0-gbbbbbbb")
        );
    }

    fn releases_response(tag: &str) -> String {
        serde_json::json!([{
            "tag_name": tag,
            "prerelease": false,
            "assets": [{ "name": "Zed-x86_64.exe", "browser_download_url": "https://test.example" }],
            "tarball_url": "https://test.example/tarball",
            "zipball_url": "https://test.example/zipball",
        }])
        .to_string()
    }

    fn is_newer(installed_commit: Option<&str>, release_tag: &str) -> bool {
        let installed_commit = installed_commit.map(|commit| AppCommitSha::new(commit.to_string()));
        AutoUpdater::check_if_release_is_newer(
            installed_commit.as_ref(),
            semver::Version::new(1, 0, 0),
            release_tag,
        )
        .expect("release tag should parse")
        .is_some()
    }

    #[test]
    fn test_release_from_installed_commit_is_not_newer() {
        assert!(!is_newer(Some("0123456789abcdef"), "v1.0.0-g0123456"));
    }

    #[test]
    fn test_release_from_another_commit_is_newer_even_with_same_version() {
        assert!(is_newer(Some("0123456789abcdef"), "v1.0.0-gfedcba9"));
    }

    #[test]
    fn test_versions_are_compared_when_installed_commit_is_unknown() {
        assert!(!is_newer(None, "v1.0.0-g0123456"));
        assert!(is_newer(None, "v1.0.1-g0123456"));
    }

    #[test]
    fn test_release_tag_round_trips_through_version_and_commit() {
        let commit = AppCommitSha::new("0123456789abcdef".to_string());
        let installed_version: Version = "1.2.3+stable.45.0123456789abcdef"
            .parse()
            .expect("version should parse");
        let tag = release_tag(&installed_version, &commit);

        assert_eq!(tag, "v1.2.3-g0123456");
        assert_eq!(release_tag_commit(&tag), Some("0123456"));
        assert_eq!(
            release_tag_version(&tag)
                .expect("release tag should parse")
                .to_string(),
            "1.2.3-g0123456"
        );
    }

    #[test]
    fn test_release_asset_names_match_bundle_scripts() {
        assert_eq!(
            release_asset_name("zed-remote-server", "linux", "x86_64"),
            "zed-remote-server-linux-x86_64.gz"
        );
        assert_eq!(
            release_asset_name("zed-remote-server", "macos", "aarch64"),
            "zed-remote-server-macos-aarch64.gz"
        );
        assert_eq!(
            release_asset_name("zed-remote-server", "windows", "x86_64"),
            "zed-remote-server-windows-x86_64.zip"
        );
    }
}
