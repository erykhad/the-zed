use anyhow::{Context as _, Result};
use client::Client;
use db::kvp::KeyValueStore;
use futures_lite::StreamExt;
use github_releases::{
    GithubRelease, GithubReleaseAsset, get_release_by_tag_name, github_releases,
};
use gpui::{
    App, AppContext as _, AsyncApp, BackgroundExecutor, Context, Entity, EventEmitter, Global,
    Task, TaskExt, Window, actions,
};
use http_client::HttpClientWithUrl;
use paths::remote_servers_dir;
use release_channel::{AppCommitSha, ReleaseChannel};
use semver::Version;
use settings::{RegisterSetting, Settings, SettingsStore};
use sha2::{Digest as _, Sha256};
use smol::fs::File;
use smol::{
    fs,
    io::{AsyncReadExt, AsyncWriteExt},
};
use std::mem;
use std::{
    env::{
        self,
        consts::{ARCH, OS},
    },
    ffi::OsStr,
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};
use util::{ResultExt as _, command::new_command};
use workspace::Workspace;
pub use zed_actions::auto_update::Check;

const SHOULD_SHOW_UPDATE_NOTIFICATION_KEY: &str = "auto-updater-should-show-updated-notification";

#[derive(Debug)]
struct MissingDependencyError(String);

impl std::fmt::Display for MissingDependencyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for MissingDependencyError {}
const POLL_INTERVAL: Duration = Duration::from_secs(60 * 60);
const NIGHTLY_POLL_INTERVAL: Duration = Duration::from_secs(15 * 60);
const REMOTE_SERVER_CACHE_LIMIT: usize = 5;

#[cfg(target_os = "linux")]
fn linux_rsync_install_hint() -> &'static str {
    let os_release = match std::fs::read_to_string("/etc/os-release") {
        Ok(os_release) => os_release,
        Err(_) => return "Please install rsync using your package manager",
    };

    let mut distribution_ids = Vec::new();
    for line in os_release.lines() {
        let trimmed = line.trim();
        if let Some(value) = trimmed.strip_prefix("ID=") {
            distribution_ids.push(value.trim_matches('"').to_ascii_lowercase());
        } else if let Some(value) = trimmed.strip_prefix("ID_LIKE=") {
            for id in value.trim_matches('"').split_whitespace() {
                distribution_ids.push(id.to_ascii_lowercase());
            }
        }
    }

    let package_manager_hint = if distribution_ids
        .iter()
        .any(|distribution_id| distribution_id == "arch")
    {
        Some("Install it with: sudo pacman -S rsync")
    } else if distribution_ids
        .iter()
        .any(|distribution_id| distribution_id == "debian" || distribution_id == "ubuntu")
    {
        Some("Install it with: sudo apt install rsync")
    } else if distribution_ids.iter().any(|distribution_id| {
        distribution_id == "fedora"
            || distribution_id == "rhel"
            || distribution_id == "centos"
            || distribution_id == "rocky"
            || distribution_id == "almalinux"
    }) {
        Some("Install it with: sudo dnf install rsync")
    } else if distribution_ids
        .iter()
        .any(|distribution_id| distribution_id == "nixos")
    {
        Some("Install pkgs.rsync from nixpkgs")
    } else {
        None
    };

    package_manager_hint.unwrap_or("Please install rsync using your package manager")
}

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
    Downloading {
        version: Version,
        /// Download progress as a fraction in the range `0.0..=1.0`, or `None`
        /// when the total download size is not yet known.
        progress: Option<f32>,
    },
    Installing {
        version: Version,
    },
    Updated {
        version: Version,
    },
    Errored {
        error: Arc<anyhow::Error>,
    },
}

impl PartialEq for AutoUpdateStatus {
    // `progress` is deliberately not compared: two `Downloading` statuses for
    // the same version are equal regardless of how far the download is.
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (AutoUpdateStatus::Idle, AutoUpdateStatus::Idle) => true,
            (AutoUpdateStatus::Checking, AutoUpdateStatus::Checking) => true,
            (
                AutoUpdateStatus::Downloading { version: v1, .. },
                AutoUpdateStatus::Downloading { version: v2, .. },
            ) => v1 == v2,
            (
                AutoUpdateStatus::Installing { version: v1 },
                AutoUpdateStatus::Installing { version: v2 },
            ) => v1 == v2,
            (
                AutoUpdateStatus::Updated { version: v1 },
                AutoUpdateStatus::Updated { version: v2 },
            ) => v1 == v2,
            (AutoUpdateStatus::Errored { error: e1 }, AutoUpdateStatus::Errored { error: e2 }) => {
                e1.to_string() == e2.to_string()
            }
            _ => false,
        }
    }
}

impl AutoUpdateStatus {
    pub fn is_updated(&self) -> bool {
        matches!(self, Self::Updated { .. })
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
    quit_subscription: Option<gpui::Subscription>,
    update_check_type: UpdateCheckType,
    _wake_subscription: gpui::Subscription,
    dismissed_status: Option<AutoUpdateStatus>,
    /// The tag of the release that has been installed and takes effect on restart.
    staged_release_tag: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ReleaseAsset {
    pub version: String,
    pub url: String,
}

struct MacOsUnmounter<'a> {
    mount_path: PathBuf,
    background_executor: &'a BackgroundExecutor,
}

impl MacOsUnmounter<'_> {
    /// Unmounts the disk image and waits for completion. This must happen
    /// before the `InstallerDir` is dropped: deleting the temp dir while the
    /// image is still mounted inside it fails silently and leaks the
    /// directory (and the downloaded DMG) in the system temp dir.
    async fn unmount(mut self) {
        let mount_path = mem::take(&mut self.mount_path);
        unmount_disk_image(&mount_path).await;
    }
}

impl Drop for MacOsUnmounter<'_> {
    fn drop(&mut self) {
        let mount_path = mem::take(&mut self.mount_path);
        // Safety net for early exits and cancellation; the happy path calls
        // `unmount`, which leaves the path empty.
        if mount_path.as_os_str().is_empty() {
            return;
        }
        self.background_executor
            .spawn(async move { unmount_disk_image(&mount_path).await })
            .detach();
    }
}

async fn unmount_disk_image(mount_path: &Path) {
    let unmount_output = new_command("hdiutil")
        .args(["detach", "-force"])
        .arg(mount_path)
        .output()
        .await;
    match unmount_output {
        Ok(output) if output.status.success() => {
            log::info!("Successfully unmounted the disk image");
        }
        Ok(output) => {
            log::error!(
                "Failed to unmount disk image: {:?}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Err(error) => {
            log::error!("Error while trying to unmount disk image: {:?}", error);
        }
    }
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

/// Matches the installer file names uploaded by the `release_*` workflows.
fn app_asset_name(os: &str, arch: &str) -> Result<String> {
    match os {
        "windows" => Ok(format!("Zed-{arch}.exe")),
        "macos" => Ok(format!("Zed-{arch}.dmg")),
        "linux" => Ok(format!("zed-linux-{arch}.tar.gz")),
        unsupported_os => anyhow::bail!("updates are not supported on {unsupported_os}"),
    }
}

/// Each platform's release workflow can publish a release on its own, so the
/// newest release does not necessarily include this platform's installer.
fn newest_release_with_asset(
    releases: Vec<GithubRelease>,
    asset_name: &str,
) -> Option<(String, GithubReleaseAsset)> {
    releases
        .into_iter()
        .filter(|release| !release.pre_release)
        .find_map(|release| {
            let asset = release
                .assets
                .into_iter()
                .find(|asset| asset.name == asset_name)?;
            Some((release.tag_name, asset))
        })
}

pub fn view_release_notes(_: &ViewReleaseNotes, cx: &mut App) -> Option<()> {
    let url = release_notes_url(cx)?;
    cx.open_url(&url);
    None
}

#[cfg(not(target_os = "windows"))]
const INSTALLER_DIR_PREFIX: &str = "zed-auto-update";

#[cfg(not(target_os = "windows"))]
struct InstallerDir(tempfile::TempDir);

#[cfg(not(target_os = "windows"))]
impl InstallerDir {
    async fn new() -> Result<Self> {
        Ok(Self(
            tempfile::Builder::new()
                .prefix(INSTALLER_DIR_PREFIX)
                .tempdir()?,
        ))
    }

    fn path(&self) -> &Path {
        self.0.path()
    }
}

#[cfg(target_os = "windows")]
struct InstallerDir(PathBuf);

#[cfg(target_os = "windows")]
impl InstallerDir {
    async fn new() -> Result<Self> {
        let installer_dir = std::env::current_exe()?
            .parent()
            .context("No parent dir for Zed.exe")?
            .join("updates");
        if smol::fs::metadata(&installer_dir).await.is_ok() {
            smol::fs::remove_dir_all(&installer_dir).await?;
        }
        smol::fs::create_dir(&installer_dir).await?;
        Ok(Self(installer_dir))
    }

    fn path(&self) -> &Path {
        self.0.as_path()
    }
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
        // On windows, executable files cannot be overwritten while they are
        // running, so we must wait to overwrite the application until quitting
        // or restarting. When quitting the app, we spawn the auto update helper
        // to finish the auto update process after Zed exits. When restarting
        // the app after an update, we use `set_restart_path` to run the auto
        // update helper instead of the app, so that it can overwrite the app
        // and then spawn the new binary.
        #[cfg(target_os = "windows")]
        let quit_subscription = Some(cx.on_app_quit(|_, _| finalize_auto_update_on_quit()));
        #[cfg(not(target_os = "windows"))]
        let quit_subscription = None;

        cx.on_app_restart(|this, _| {
            this.quit_subscription.take();
        })
        .detach();

        // A download or check that was in flight when the machine went to sleep
        // is almost certainly riding a TCP connection that silently died during
        // suspend, so it would otherwise appear to stall indefinitely.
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
            quit_subscription,
            update_check_type: UpdateCheckType::Automatic,
            _wake_subscription: wake_subscription,
            dismissed_status: None,
            staged_release_tag: None,
        }
    }

    fn restart_after_wake(&mut self, cx: &mut Context<Self>) {
        // Only network phases can be safely restarted. `Installing` is a local
        // operation (mounting a dmg, rsync, etc.) that must not be interrupted.
        if !matches!(
            self.status,
            AutoUpdateStatus::Checking | AutoUpdateStatus::Downloading { .. }
        ) {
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
            if cfg!(target_os = "windows") {
                cleanup_windows()
                    .await
                    .context("failed to cleanup old directories")
                    .log_err();
            }

            #[cfg(all(not(target_os = "windows"), not(test)))]
            cx.background_spawn(cleanup_stale_installer_dirs()).detach();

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
                    let is_missing_dependency =
                        error.downcast_ref::<MissingDependencyError>().is_some();
                    this.status = match check_type {
                        UpdateCheckType::Automatic if is_missing_dependency => {
                            log::warn!("auto-update: {}", error);
                            AutoUpdateStatus::Errored {
                                error: Arc::new(error),
                            }
                        }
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

        let asset_name = release_asset_name(asset, os, arch);
        let (tag_name, release_asset) = match version {
            Some(version) => {
                // A remote server must come from the exact same build as this client,
                // so look up the release by this build's commit rather than its version.
                let commit_sha = cx
                    .update(|cx| AppCommitSha::try_global(cx))
                    .context("this build has no commit SHA, so its release cannot be found")?;
                let tag = release_tag(&version, &commit_sha);
                let GithubRelease {
                    tag_name, assets, ..
                } = get_release_by_tag_name(RELEASES_REPOSITORY, &tag, http_client)
                    .await
                    .with_context(|| {
                        format!("fetching release {tag} from {RELEASES_REPOSITORY}")
                    })?;
                let release_asset = assets
                    .into_iter()
                    .find(|release_asset| release_asset.name == asset_name)
                    .with_context(|| {
                        format!(
                            "release {tag_name} has no {asset_name}; the release workflow may not build this platform"
                        )
                    })?;
                (tag_name, release_asset)
            }
            None => {
                let releases = github_releases(RELEASES_REPOSITORY, http_client)
                    .await
                    .with_context(|| format!("fetching releases from {RELEASES_REPOSITORY}"))?;
                newest_release_with_asset(releases, &asset_name).with_context(|| {
                    format!("no release of {RELEASES_REPOSITORY} has {asset_name}")
                })?
            }
        };

        Ok(ReleaseAsset {
            version: tag_name.strip_prefix('v').unwrap_or(&tag_name).to_string(),
            url: release_asset.browser_download_url,
        })
    }

    async fn update(this: Entity<Self>, cx: &mut AsyncApp) -> Result<()> {
        let (http_client, installed_version, previous_status, staged_release_tag) =
            this.read_with(cx, |this, _| {
                (
                    this.client.http_client(),
                    this.current_version.clone(),
                    this.status.clone(),
                    this.staged_release_tag.clone(),
                )
            });

        Self::check_dependencies()?;

        this.update(cx, |this, cx| {
            this.status = AutoUpdateStatus::Checking;
            log::info!("Auto Update: checking for updates");
            cx.notify();
        });

        let asset_name = app_asset_name(OS, ARCH)?;
        let releases = github_releases(RELEASES_REPOSITORY, http_client.clone())
            .await
            .with_context(|| format!("fetching releases from {RELEASES_REPOSITORY}"))?;
        let (release_tag, asset) = newest_release_with_asset(releases, &asset_name)
            .with_context(|| format!("no release of {RELEASES_REPOSITORY} has {asset_name}"))?;
        let app_commit_sha = cx.update(|cx| AppCommitSha::try_global(cx));
        let newer_version = Self::check_if_release_is_newer(
            staged_release_tag.as_deref(),
            app_commit_sha.as_ref(),
            installed_version,
            &release_tag,
        )?;

        let Some(newer_version) = newer_version else {
            this.update(cx, |this, cx| {
                this.status = match previous_status {
                    AutoUpdateStatus::Updated { .. } => previous_status,
                    _ => {
                        if this.update_check_type.is_manual() {
                            cx.emit(AutoUpdateEvent::UpToDate);
                        }
                        AutoUpdateStatus::Idle
                    }
                };
                cx.notify();
            });
            return Ok(());
        };

        this.update(cx, |this, cx| {
            this.status = AutoUpdateStatus::Downloading {
                version: newer_version.clone(),
                progress: None,
            };
            cx.notify();
        });

        let installer_dir = InstallerDir::new()
            .await
            .context("Failed to create installer dir")?;
        let target_path = Self::target_path(&installer_dir).await?;
        let progress_entity = this.clone();
        let mut progress_cx = cx.clone();
        download_release(
            &target_path,
            &asset.browser_download_url,
            asset.digest.as_deref(),
            http_client,
            move |progress| {
                progress_entity.update(&mut progress_cx, |this, cx| {
                    if let AutoUpdateStatus::Downloading {
                        progress: current_progress,
                        ..
                    } = &mut this.status
                    {
                        *current_progress = progress;
                        cx.notify();
                    }
                });
            },
        )
        .await
        .with_context(|| format!("Failed to download update to {}", target_path.display()))?;

        this.update(cx, |this, cx| {
            this.status = AutoUpdateStatus::Installing {
                version: newer_version.clone(),
            };
            cx.notify();
        });

        #[cfg(test)]
        let install_result = match cx
            .try_read_global::<tests::InstallOverride, _>(|g, _| g.0.clone())
            .map(|test_install| test_install(&target_path, cx))
        {
            Some(result) => result,
            None => return Ok(()),
        };

        #[cfg(not(test))]
        let install_result = {
            let running_app_path = cx.update(|cx| cx.app_path())?;
            let background_executor = cx.background_executor().clone();
            let channel = cx.update(|cx| ReleaseChannel::global(cx).dev_name());
            cx.background_spawn(Self::install_release(
                installer_dir,
                target_path.clone(),
                running_app_path,
                channel,
                background_executor,
            ))
            .await
        };
        let new_binary_path = install_result
            .with_context(|| format!("Failed to install update at: {}", target_path.display()))?;
        if let Some(new_binary_path) = new_binary_path {
            cx.update(|cx| cx.set_restart_path(new_binary_path));
        }

        this.update(cx, |this, cx| {
            this.staged_release_tag = Some(release_tag);
            this.set_should_show_update_notification(true, cx)
                .detach_and_log_err(cx);
            this.status = AutoUpdateStatus::Updated {
                version: newer_version,
            };
            cx.notify();
        });
        Ok(())
    }

    /// Several fork builds can share one Cargo version, so a release is identified
    /// by the commit in its tag. Any release built from a different commit than the
    /// installed one counts as newer. Once an update is staged, releases are
    /// compared against it instead, so that it isn't downloaded again.
    fn check_if_release_is_newer(
        staged_release_tag: Option<&str>,
        app_commit_sha: Option<&AppCommitSha>,
        installed_version: Version,
        release_tag: &str,
    ) -> Result<Option<Version>> {
        let release_version = release_tag_version(release_tag)?;

        if let Some(staged_release_tag) = staged_release_tag {
            return Ok((staged_release_tag != release_tag).then_some(release_version));
        }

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

    fn check_dependencies() -> Result<()> {
        #[cfg(target_os = "linux")]
        if which::which("rsync").is_err() {
            let install_hint = linux_rsync_install_hint();
            return Err(MissingDependencyError(format!(
                "rsync is required for auto-updates but is not installed. {install_hint}"
            ))
            .into());
        }

        #[cfg(target_os = "macos")]
        anyhow::ensure!(
            which::which("rsync").is_ok(),
            "Could not auto-update because the required rsync utility was not found."
        );

        Ok(())
    }

    async fn target_path(installer_dir: &InstallerDir) -> Result<PathBuf> {
        let filename = match OS {
            "macos" => anyhow::Ok("Zed.dmg"),
            "linux" => Ok("zed.tar.gz"),
            "windows" => Ok("Zed.exe"),
            unsupported_os => anyhow::bail!("not supported: {unsupported_os}"),
        }?;

        Ok(installer_dir.path().join(filename))
    }

    #[cfg_attr(test, allow(dead_code))]
    async fn install_release(
        installer_dir: InstallerDir,
        target_path: PathBuf,
        running_app_path: PathBuf,
        channel: &str,
        background_executor: BackgroundExecutor,
    ) -> Result<Option<PathBuf>> {
        match OS {
            "macos" => {
                install_release_macos(
                    &installer_dir,
                    &target_path,
                    running_app_path,
                    &background_executor,
                )
                .await
            }
            "linux" => {
                install_release_linux(&installer_dir, &target_path, channel, running_app_path).await
            }
            "windows" => install_release_windows(&target_path).await,
            unsupported_os => anyhow::bail!("not supported: {unsupported_os}"),
        }
    }

    pub fn set_should_show_update_notification(
        &self,
        should_show: bool,
        cx: &App,
    ) -> Task<Result<()>> {
        let kvp = KeyValueStore::global(cx);
        cx.background_spawn(async move {
            if should_show {
                kvp.write_kvp(
                    SHOULD_SHOW_UPDATE_NOTIFICATION_KEY.to_string(),
                    "".to_string(),
                )
                .await?;
            } else {
                kvp.delete_kvp(SHOULD_SHOW_UPDATE_NOTIFICATION_KEY.to_string())
                    .await?;
            }
            Ok(())
        })
    }

    pub fn should_show_update_notification(&self, cx: &App) -> Task<Result<bool>> {
        let kvp = KeyValueStore::global(cx);
        cx.background_spawn(async move {
            Ok(kvp.read_kvp(SHOULD_SHOW_UPDATE_NOTIFICATION_KEY)?.is_some())
        })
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

async fn download_release(
    target_path: &Path,
    url: &str,
    expected_sha256: Option<&str>,
    client: Arc<HttpClientWithUrl>,
    mut on_progress: impl FnMut(Option<f32>),
) -> Result<()> {
    let mut target_file = File::create(&target_path).await?;

    let mut response = client.get(url, Default::default(), true).await?;
    anyhow::ensure!(
        response.status().is_success(),
        "failed to download update: {:?}",
        response.status()
    );

    let total_bytes = response
        .headers()
        .get(http_client::http::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|total_bytes| *total_bytes > 0);

    let mut hasher = Sha256::new();
    let mut downloaded_bytes: u64 = 0;
    let mut last_reported_percent: Option<u8> = None;
    let mut buffer = [0u8; 8192];
    let body = response.body_mut();
    loop {
        let bytes_read = body.read(&mut buffer).await?;
        if bytes_read == 0 {
            break;
        }
        let chunk = &buffer[..bytes_read];
        target_file.write_all(chunk).await?;
        hasher.update(chunk);
        downloaded_bytes += bytes_read as u64;

        if let Some(total_bytes) = total_bytes {
            let fraction = (downloaded_bytes as f32 / total_bytes as f32).clamp(0.0, 1.0);
            // Only report when the whole-number percentage changes to avoid notifying the UI on every chunk.
            let percent = (fraction * 100.0) as u8;
            if last_reported_percent != Some(percent) {
                last_reported_percent = Some(percent);
                on_progress(Some(fraction));
            }
        }
    }
    target_file.flush().await?;
    if total_bytes.is_some() && last_reported_percent != Some(100) {
        on_progress(Some(1.0));
    }

    // The installer is executed, so a corrupted or tampered download must not get that far.
    if let Some(expected_sha256) = expected_sha256 {
        let actual_sha256 = format!("{:x}", hasher.finalize());
        anyhow::ensure!(
            actual_sha256.eq_ignore_ascii_case(expected_sha256),
            "downloaded update has SHA-256 {actual_sha256}, but the release lists {expected_sha256}"
        );
    }
    log::info!("downloaded update. path:{:?}", target_path);

    Ok(())
}

async fn install_release_linux(
    temp_dir: &InstallerDir,
    downloaded_tar_gz: &Path,
    channel: &str,
    running_app_path: PathBuf,
) -> Result<Option<PathBuf>> {
    let home_dir = PathBuf::from(env::var("HOME").context("no HOME env var set")?);

    let extracted = temp_dir.path().join("zed");
    fs::create_dir_all(&extracted)
        .await
        .context("failed to create directory into which to extract update")?;

    let mut cmd = new_command("tar");
    cmd.arg("-xzf")
        .arg(&downloaded_tar_gz)
        .arg("-C")
        .arg(&extracted);
    let output = cmd
        .output()
        .await
        .with_context(|| "failed to extract: {cmd}")?;

    anyhow::ensure!(
        output.status.success(),
        "failed to extract {:?} to {:?}: {:?}",
        downloaded_tar_gz,
        extracted,
        String::from_utf8_lossy(&output.stderr)
    );

    let suffix = if channel != "stable" {
        format!("-{}", channel)
    } else {
        String::default()
    };
    let app_folder_name = format!("zed{}.app", suffix);

    let from = extracted.join(&app_folder_name);
    let mut to = home_dir.join(".local");

    let expected_suffix = format!("{}/libexec/zed-editor", app_folder_name);

    if let Some(prefix) = running_app_path
        .to_str()
        .and_then(|str| str.strip_suffix(&expected_suffix))
    {
        to = PathBuf::from(prefix);
    }

    let mut cmd = new_command("rsync");
    cmd.args(["-av", "--delete"]).arg(&from).arg(&to);
    let output = cmd
        .output()
        .await
        .with_context(|| "failed to rsync: {cmd}")?;

    anyhow::ensure!(
        output.status.success(),
        "failed to copy Zed update from {:?} to {:?}: {:?}",
        from,
        to,
        String::from_utf8_lossy(&output.stderr)
    );

    Ok(Some(to.join(expected_suffix)))
}

async fn install_release_macos(
    temp_dir: &InstallerDir,
    downloaded_dmg: &Path,
    running_app_path: PathBuf,
    background_executor: &BackgroundExecutor,
) -> Result<Option<PathBuf>> {
    let running_app_filename = running_app_path
        .file_name()
        .with_context(|| format!("invalid running app path {running_app_path:?}"))?;

    let mount_path = temp_dir.path().join("Zed");
    let mut mounted_app_path: OsString = mount_path.join(running_app_filename).into();

    mounted_app_path.push("/");
    let mut cmd = new_command("hdiutil");
    cmd.args(["attach", "-nobrowse"])
        .arg(&downloaded_dmg)
        .arg("-mountroot")
        .arg(temp_dir.path());
    let output = cmd
        .output()
        .await
        .with_context(|| "failed to mount: {cmd}")?;

    anyhow::ensure!(
        output.status.success(),
        "failed to mount: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );

    let unmounter = MacOsUnmounter {
        mount_path: mount_path.clone(),
        background_executor,
    };

    let mut cmd = new_command("rsync");
    cmd.args(["-av", "--delete", "--exclude", "Icon?"])
        .arg(&mounted_app_path)
        .arg(&running_app_path);
    let rsync_output = cmd.output().await;

    // Await the unmount (even if rsync failed) so that the installer temp dir
    // can be deleted once this function returns.
    unmounter.unmount().await;

    let output = rsync_output.with_context(|| "failed to rsync: {cmd}")?;

    anyhow::ensure!(
        output.status.success(),
        "failed to copy app: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );

    Ok(None)
}

/// Removes stale installer dirs from the system temp dir. Older Zed versions
/// leaked one per update by deleting the dir while the downloaded disk image
/// was still mounted inside it, which made the deletion fail silently.
#[cfg(any(rust_analyzer, all(not(target_os = "windows"), not(test))))]
async fn cleanup_stale_installer_dirs() {
    const STALE_INSTALLER_DIR_AGE: Duration = Duration::from_secs(24 * 60 * 60);

    let temp_dir = std::env::temp_dir();
    let Ok(mut entries) = fs::read_dir(&temp_dir).await else {
        log::warn!("failed to read temp dir {temp_dir:?} while cleaning up installer dirs");
        return;
    };
    while let Some(entry) = entries.next().await {
        let Ok(entry) = entry else {
            continue;
        };
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with(INSTALLER_DIR_PREFIX)
        {
            continue;
        }
        // Leave recent dirs alone, as they may belong to an update currently
        // in progress in another Zed instance.
        let is_stale = entry.metadata().await.ok().is_some_and(|metadata| {
            metadata.is_dir()
                && metadata.modified().ok().is_some_and(|modified| {
                    SystemTime::now()
                        .duration_since(modified)
                        .is_ok_and(|age| age > STALE_INSTALLER_DIR_AGE)
                })
        });
        if is_stale {
            if let Err(error) = fs::remove_dir_all(entry.path()).await {
                log::warn!(
                    "failed to remove stale installer dir {:?}: {error}",
                    entry.path()
                );
            } else {
                log::info!("removed stale installer dir {:?}", entry.path());
            }
        }
    }
}

async fn cleanup_windows() -> Result<()> {
    let parent = std::env::current_exe()?
        .parent()
        .context("No parent dir for Zed.exe")?
        .to_owned();

    // keep in sync with crates/auto_update_helper/src/updater.rs
    for directory in ["updates", "install", "old"] {
        let path = parent.join(directory);
        match smol::fs::remove_dir(&path).await {
            Ok(()) => {}
            // A directory that still has files in it holds an update that is
            // applied when Zed quits, so it must be kept.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
                ) => {}
            Err(error) => log::warn!("failed to remove {path:?}: {error}"),
        }
    }

    Ok(())
}

async fn install_release_windows(downloaded_installer: &Path) -> Result<Option<PathBuf>> {
    let mut cmd = new_command(downloaded_installer);
    cmd.arg("/verysilent")
        .arg("/update=true")
        .arg("/MERGETASKS=!desktopicon");
    let output = cmd.output().await?;
    anyhow::ensure!(
        output.status.success(),
        "failed to start installer: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    // We return the path to the update helper program, because it will
    // perform the final steps of the update process, copying the new binary,
    // deleting the old one, and launching the new binary.
    let helper_path = std::env::current_exe()?
        .parent()
        .context("No parent dir for Zed.exe")?
        .join("tools")
        .join("auto_update_helper.exe");
    Ok(Some(helper_path))
}

pub async fn finalize_auto_update_on_quit() {
    let Some(installer_path) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.join("updates")))
    else {
        return;
    };

    // The installer will create a flag file after it finishes updating
    let flag_file = installer_path.join("versions.txt");
    if flag_file.exists()
        && let Some(helper) = installer_path
            .parent()
            .map(|p| p.join("tools").join("auto_update_helper.exe"))
    {
        let mut command = new_command(helper);
        command.arg("--launch");
        command.arg("false");
        command
            .status()
            .await
            .context("failed to run the auto update helper")
            .log_err();
    }
}

#[cfg(test)]
mod tests {
    use client::Client;
    use futures::channel::oneshot;
    use gpui::TestAppContext;
    use http_client::{FakeHttpClient, Response};
    use settings::default_settings;
    use std::{
        rc::Rc,
        sync::{
            Arc,
            atomic::{self, AtomicUsize},
        },
    };
    use tempfile::tempdir;

    #[ctor::ctor(unsafe)]
    fn init_logger() {
        zlog::init_test();
    }

    use super::*;

    pub(super) struct InstallOverride(pub Rc<dyn Fn(&Path, &AsyncApp) -> Result<Option<PathBuf>>>);
    impl Global for InstallOverride {}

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
    async fn test_auto_update_downloads(cx: &mut TestAppContext) {
        cx.background_executor.allow_parking();
        zlog::init_test();
        let published_tag = Arc::new(parking_lot::Mutex::new("v0.100.0-gaaaaaaa".to_string()));
        let download_count = Arc::new(AtomicUsize::new(0));
        let (first_download_tx, first_download_rx) = oneshot::channel::<String>();

        cx.update(|cx| {
            settings::init(cx);

            let current_version = semver::Version::new(0, 100, 0);
            release_channel::init_test(current_version, ReleaseChannel::Stable, cx);
            AppCommitSha::set_global(AppCommitSha::new("aaaaaaa1111111".to_string()), cx);

            let published_tag = published_tag.clone();
            let download_count = download_count.clone();
            let first_download_rx = Arc::new(parking_lot::Mutex::new(Some(first_download_rx)));
            let fake_client_http = FakeHttpClient::create(move |req| {
                let published_tag = published_tag.lock().clone();
                let download_count = download_count.clone();
                let first_download_rx = first_download_rx.clone();
                async move {
                    let releases_path = format!("/repos/{RELEASES_REPOSITORY}/releases");
                    let (status, body) = if req.uri().path() == releases_path {
                        (200, releases_response(&published_tag))
                    } else if req.uri().path() == "/download" {
                        download_count.fetch_add(1, atomic::Ordering::SeqCst);
                        // The first download is held back so the test can observe it in progress.
                        let first_download_rx = first_download_rx.lock().take();
                        let body = match first_download_rx {
                            Some(first_download_rx) => first_download_rx.await?,
                            None => "<later-zed-update>".to_string(),
                        };
                        (200, body)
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

        *published_tag.lock() = "v0.100.0-gbbbbbbb".to_string();
        cx.background_executor.advance_clock(POLL_INTERVAL);
        let status = wait_for_status(cx, &auto_updater, |status| {
            !matches!(status, AutoUpdateStatus::Idle | AutoUpdateStatus::Checking)
        })
        .await;
        assert_eq!(
            status,
            AutoUpdateStatus::Downloading {
                version: version_of("v0.100.0-gbbbbbbb"),
                progress: None,
            }
        );

        let install_dir = Arc::new(tempdir().expect("failed to create install dir"));
        let installed_path = install_dir.path().join("zed");
        cx.update(|cx| {
            let installed_path = installed_path.clone();
            cx.set_global(InstallOverride(Rc::new(move |target_path, _cx| {
                std::fs::copy(target_path, &installed_path)?;
                Ok(Some(installed_path.clone()))
            })));
        });
        first_download_tx
            .send("<fake-zed-update>".to_owned())
            .expect("download request should be waiting");

        let status = wait_for_status(cx, &auto_updater, |status| {
            !matches!(status, AutoUpdateStatus::Downloading { .. })
        })
        .await;
        assert_eq!(
            status,
            AutoUpdateStatus::Updated {
                version: version_of("v0.100.0-gbbbbbbb")
            }
        );

        // Polling again finds the release that is already staged, so it isn't downloaded twice.
        cx.background_executor.advance_clock(POLL_INTERVAL);
        let status = wait_for_status(cx, &auto_updater, |status| {
            !matches!(status, AutoUpdateStatus::Checking)
        })
        .await;
        assert_eq!(
            status,
            AutoUpdateStatus::Updated {
                version: version_of("v0.100.0-gbbbbbbb")
            }
        );
        assert_eq!(download_count.load(atomic::Ordering::SeqCst), 1);

        // A release published after the staged one replaces it.
        *published_tag.lock() = "v0.100.0-gccccccc".to_string();
        cx.background_executor.advance_clock(POLL_INTERVAL);
        let newest_update = AutoUpdateStatus::Updated {
            version: version_of("v0.100.0-gccccccc"),
        };
        wait_for_status(cx, &auto_updater, |status| *status == newest_update).await;
        assert_eq!(download_count.load(atomic::Ordering::SeqCst), 2);

        let will_restart = cx.expect_restart();
        cx.update(|cx| cx.restart());
        let (path, arguments) = will_restart.await.expect("app should restart");
        assert!(arguments.is_empty());
        assert_eq!(path, Some(installed_path.clone()));
        assert_eq!(
            std::fs::read_to_string(&installed_path).expect("update should be installed"),
            "<later-zed-update>"
        );
    }

    async fn wait_for_status(
        cx: &mut TestAppContext,
        auto_updater: &Entity<AutoUpdater>,
        is_done: impl Fn(&AutoUpdateStatus) -> bool,
    ) -> AutoUpdateStatus {
        loop {
            cx.background_executor.timer(Duration::from_millis(0)).await;
            cx.run_until_parked();
            let status = auto_updater.read_with(cx, |updater, _| updater.status());
            if is_done(&status) {
                return status;
            }
        }
    }

    fn version_of(release_tag: &str) -> Version {
        release_tag_version(release_tag).expect("release tag should parse")
    }

    fn releases_response(tag: &str) -> String {
        let asset_name = app_asset_name(OS, ARCH).expect("tests run on a supported OS");
        serde_json::json!([{
            "tag_name": tag,
            "prerelease": false,
            "assets": [{ "name": asset_name, "browser_download_url": "https://test.example/download" }],
            "tarball_url": "https://test.example/tarball",
            "zipball_url": "https://test.example/zipball",
        }])
        .to_string()
    }

    fn release_json(tag: &str, pre_release: bool, asset_names: &[&str]) -> serde_json::Value {
        let assets = asset_names
            .iter()
            .map(|name| {
                serde_json::json!({
                    "name": name,
                    "browser_download_url": format!("https://test.example/{tag}/{name}"),
                })
            })
            .collect::<Vec<_>>();
        serde_json::json!({
            "tag_name": tag,
            "prerelease": pre_release,
            "assets": assets,
            "tarball_url": "https://test.example/tarball",
            "zipball_url": "https://test.example/zipball",
        })
    }

    fn newest_tag_with_asset(releases: Vec<serde_json::Value>, asset_name: &str) -> Option<String> {
        let releases: Vec<GithubRelease> =
            serde_json::from_value(serde_json::Value::Array(releases))
                .expect("test releases should deserialize");
        newest_release_with_asset(releases, asset_name).map(|(tag, _)| tag)
    }

    #[test]
    fn test_newest_release_with_asset_skips_releases_without_this_platform() {
        let releases = vec![
            release_json("v1.0.0-gccccccc", false, &["Zed-aarch64.dmg"]),
            release_json("v1.0.0-gbbbbbbb", true, &["Zed-x86_64.exe"]),
            release_json(
                "v1.0.0-gaaaaaaa",
                false,
                &["Zed-x86_64.exe", "Zed-aarch64.dmg"],
            ),
        ];
        assert_eq!(
            newest_tag_with_asset(releases.clone(), "Zed-x86_64.exe").as_deref(),
            Some("v1.0.0-gaaaaaaa")
        );
        assert_eq!(
            newest_tag_with_asset(releases.clone(), "Zed-aarch64.dmg").as_deref(),
            Some("v1.0.0-gccccccc")
        );
        assert_eq!(
            newest_tag_with_asset(releases, "zed-linux-x86_64.tar.gz"),
            None
        );
    }

    #[gpui::test]
    async fn test_download_release_reports_progress(cx: &mut TestAppContext) {
        cx.background_executor.allow_parking();

        let body = vec![0u8; 20_000];
        let content_length = body.len();

        let client = FakeHttpClient::create(move |_req| {
            let body = body.clone();
            async move {
                Ok(Response::builder()
                    .status(200)
                    .header(
                        http_client::http::header::CONTENT_LENGTH,
                        body.len().to_string(),
                    )
                    .body(body.into())?)
            }
        });

        let temp_dir = tempdir().expect("failed to create temp dir");
        let target_path = temp_dir.path().join("zed-download");

        let reported = Rc::new(std::cell::RefCell::new(Vec::<f32>::new()));
        download_release(
            &target_path,
            "https://test.example/download",
            None,
            client,
            {
                let reported = reported.clone();
                move |fraction| {
                    if let Some(fraction) = fraction {
                        reported.borrow_mut().push(fraction);
                    }
                }
            },
        )
        .await
        .expect("download should succeed");

        let reported = reported.borrow();
        assert!(
            reported.len() >= 2,
            "expected progress to be reported across multiple reads, got {reported:?}"
        );
        assert_eq!(
            reported.last().copied(),
            Some(1.0),
            "download should finish at 100%"
        );
        for fraction in reported.iter() {
            assert!(
                (0.0..=1.0).contains(fraction),
                "progress {fraction} out of range"
            );
        }
        for pair in reported.windows(2) {
            assert!(
                pair[0] <= pair[1],
                "progress must not decrease: {reported:?}"
            );
        }

        let downloaded_len = std::fs::metadata(&target_path)
            .expect("download should exist")
            .len();
        assert_eq!(downloaded_len, content_length as u64);
    }

    #[gpui::test]
    async fn test_download_release_without_content_length_reports_no_progress(
        cx: &mut TestAppContext,
    ) {
        cx.background_executor.allow_parking();

        let body = vec![0u8; 20_000];
        let content_length = body.len();

        let client = FakeHttpClient::create(move |_req| {
            let body = body.clone();
            async move { Ok(Response::builder().status(200).body(body.into())?) }
        });

        let temp_dir = tempdir().expect("failed to create temp dir");
        let target_path = temp_dir.path().join("zed-download");

        let reported = Rc::new(std::cell::RefCell::new(Vec::<Option<f32>>::new()));
        download_release(
            &target_path,
            "https://test.example/download",
            None,
            client,
            {
                let reported = reported.clone();
                move |fraction| {
                    reported.borrow_mut().push(fraction);
                }
            },
        )
        .await
        .expect("download should succeed");

        assert!(
            reported.borrow().is_empty(),
            "progress should not be reported when the total size is unknown, got {:?}",
            reported.borrow()
        );

        let downloaded_len = std::fs::metadata(&target_path)
            .expect("download should exist")
            .len();
        assert_eq!(downloaded_len, content_length as u64);
    }

    #[gpui::test]
    async fn test_download_release_checks_sha256(cx: &mut TestAppContext) {
        cx.background_executor.allow_parking();

        let body = b"<fake-zed-update>".to_vec();
        let expected_sha256 = format!("{:x}", Sha256::digest(&body));
        let client = FakeHttpClient::create(move |_req| {
            let body = body.clone();
            async move { Ok(Response::builder().status(200).body(body.into())?) }
        });
        let temp_dir = tempdir().expect("failed to create temp dir");
        let target_path = temp_dir.path().join("zed-download");

        download_release(
            &target_path,
            "https://test.example/download",
            Some(&expected_sha256.to_uppercase()),
            client.clone(),
            |_| {},
        )
        .await
        .expect("a matching SHA-256 should be accepted");

        let wrong_sha256 = "0".repeat(64);
        let error = download_release(
            &target_path,
            "https://test.example/download",
            Some(&wrong_sha256),
            client,
            |_| {},
        )
        .await
        .expect_err("a different SHA-256 should be rejected");
        assert!(
            error.to_string().contains(&wrong_sha256),
            "unexpected error: {error}"
        );
    }

    fn is_newer(installed_commit: Option<&str>, release_tag: &str) -> bool {
        is_newer_than_staged(None, installed_commit, release_tag)
    }

    fn is_newer_than_staged(
        staged_release_tag: Option<&str>,
        installed_commit: Option<&str>,
        release_tag: &str,
    ) -> bool {
        let installed_commit = installed_commit.map(|commit| AppCommitSha::new(commit.to_string()));
        AutoUpdater::check_if_release_is_newer(
            staged_release_tag,
            installed_commit.as_ref(),
            semver::Version::new(1, 0, 0),
            release_tag,
        )
        .expect("release tag should parse")
        .is_some()
    }

    #[test]
    fn test_release_is_compared_against_the_staged_update() {
        let installed_commit = Some("0123456789abcdef");
        assert!(!is_newer_than_staged(
            Some("v1.0.0-gfedcba9"),
            installed_commit,
            "v1.0.0-gfedcba9"
        ));
        assert!(is_newer_than_staged(
            Some("v1.0.0-gfedcba9"),
            installed_commit,
            "v1.0.0-g1111111"
        ));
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
    fn test_app_asset_names_match_release_workflows() {
        assert_eq!(
            app_asset_name("windows", "x86_64").expect("windows is supported"),
            "Zed-x86_64.exe"
        );
        assert_eq!(
            app_asset_name("macos", "aarch64").expect("macos is supported"),
            "Zed-aarch64.dmg"
        );
        assert_eq!(
            app_asset_name("linux", "x86_64").expect("linux is supported"),
            "zed-linux-x86_64.tar.gz"
        );
        assert!(app_asset_name("freebsd", "x86_64").is_err());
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
