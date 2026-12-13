use crate::{RotatingLogFile, handle_settings_file_changes, init_paths, node_settings};
use agent_client_protocol::{ByteStreams, v2::schema as acp};
use anyhow::{Context as _, Result, anyhow};
use client::ProxySettings;
use collections::HashMap;
use fs::{Fs, RealFs};
use futures::{
    AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, FutureExt as _, StreamExt as _,
    channel::{mpsc, oneshot},
    future::BoxFuture,
};
use gpui::{App, AppContext as _, AsyncApp, Entity, Task};
use gpui_tokio::Tokio;
use host::{
    AgentLauncher, AgentProcess, CLAUDE_AGENT_ID, ClaudeUsageEndpoint, ExitRules, Host, HostNotice,
    HostVersion, LaunchDescription,
};
use http_client::{HttpClient, read_no_proxy_from_env};
use net::async_net::{UnixListener, UnixStream};
use node_runtime::NodeRuntime;
use project::{
    AgentRegistryStore, AgentServerStore, ExternalAgentSource, ProjectEnvironment,
    agent_server_store::{AgentInstallationLease, AgentServerCommand, ResolvedAgentServerCommand},
    worktree_store::{WorktreeIdCounter, WorktreeStore},
};
use release_channel::{AppCommitSha, AppVersion, RELEASE_CHANNEL};
use remote::json_log::LogRecord;
use reqwest_client::ReqwestClient;
use settings::{
    ContextServerSettingsContent, MergeFromTrait as _, Settings as _, SettingsFile, SettingsStore,
    watch_config_file,
};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs::File,
    io::Write as _,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

/// `agent_servers` sets this id; `remote_server` doesn't depend on it.
const GEMINI_ID: &str = "gemini";

const HOST_START_TIMEOUT: Duration = Duration::from_secs(20);

/// Where this user's Host for this release channel keeps its lock, socket and
/// records. The records hold agent launches, environment included, so they too
/// must stay in the user-only folder.
struct HostPaths {
    folder: PathBuf,
    lock_file: PathBuf,
    socket: PathBuf,
    records_file: PathBuf,
    log_file: PathBuf,
}

impl HostPaths {
    fn new() -> Self {
        let channel = RELEASE_CHANNEL.dev_name();
        let folder = paths::remote_server_state_dir().join(format!("host-{channel}"));
        Self {
            lock_file: folder.join("host.lock"),
            socket: folder.join("host.sock"),
            records_file: folder.join("threads.db"),
            log_file: paths::logs_dir().join(format!("host-{channel}.log")),
            folder,
        }
    }
}

pub(crate) fn execute_host() -> Result<()> {
    init_paths()?;
    let paths = HostPaths::new();
    init_logging_host(&paths.log_file)?;
    ensure_user_only_folder(&paths.folder)?;
    let Some(_lock) = wait_for_lock(&paths.lock_file, &paths.socket, HOST_START_TIMEOUT)? else {
        log::info!("another Host is running");
        return Ok(());
    };
    log::info!("starting the Host with PID {}", std::process::id());

    if let Err(error) = std::fs::remove_file(&paths.socket)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        return Err(error).context("removing the socket a previous Host left behind");
    }
    let listener = UnixListener::bind(&paths.socket)
        .with_context(|| format!("listening on {:?}", paths.socket))?;

    #[cfg(target_os = "linux")]
    let logind_kills_host = logind::kills_host();
    #[cfg(not(target_os = "linux"))]
    let logind_kills_host = false;
    if logind_kills_host {
        log::warn!(
            "logind ends this user's processes, the Host among them, when the last ssh session \
             ends. Run `loginctl enable-linger` to keep Threads running."
        );
    }

    let app = gpui_platform::headless();
    #[cfg(unix)]
    let shell_env_loaded_rx = {
        use util::ResultExt as _;
        let (shell_env_loaded_tx, shell_env_loaded_rx) = oneshot::channel();
        app.background_executor()
            .spawn(async {
                util::load_login_shell_environment().await.log_err();
                if shell_env_loaded_tx.send(()).is_err() {
                    log::debug!("the Host stopped before the login shell's environment loaded");
                }
            })
            .detach();
        Some(shell_env_loaded_rx)
    };
    #[cfg(windows)]
    let shell_env_loaded_rx: Option<oneshot::Receiver<()>> = None;

    let no_browser = !crate::is_wsl_interop();
    let records_file = paths.records_file;
    let socket = paths.socket;
    let executable = std::env::current_exe().context("finding this binary")?;
    let server_folder = server_folder();
    app.run(move |cx| {
        settings::init(cx);
        let app_commit_sha =
            option_env!("ZED_COMMIT_SHA").map(|sha| AppCommitSha::new(sha.to_owned()));
        release_channel::init(
            AppVersion::load(
                env!("ZED_PKG_VERSION"),
                option_env!("ZED_BUILD_ID"),
                app_commit_sha,
            ),
            cx,
        );
        gpui_tokio::init(cx);

        let fs = RealFs::new(None, cx.background_executor().clone());
        let (settings_file, watcher_task) = watch_config_file(
            cx.background_executor(),
            fs.clone(),
            paths::settings_file().clone(),
        );
        handle_settings_file_changes(settings_file, watcher_task, cx, |error, _| {
            if let Some(error) = error {
                log::error!("failed to load server settings: {error}");
            }
        });
        let node_settings_rx = node_settings(cx);

        let http_client = match host_http_client(cx) {
            Ok(http_client) => http_client,
            Err(error) => {
                log::error!("failed to start the Host: {error:#}");
                cx.quit();
                return;
            }
        };
        let node_runtime =
            NodeRuntime::new(http_client.clone(), shell_env_loaded_rx, node_settings_rx);
        AgentRegistryStore::init_global(cx, fs.clone(), http_client.clone());
        let usage_endpoint = ClaudeUsageEndpoint::new(http_client.clone());
        let launcher = HostAgentLauncher::new(fs, http_client, node_runtime, None, no_browser, cx);
        let executor = cx.background_executor().scheduler_executor();
        cx.spawn(async move |cx| {
            let host = match Host::open(executor, Arc::new(launcher), &records_file).await {
                Ok(host) => host,
                Err(error) => {
                    log::error!("failed to open the Host's records {records_file:?}: {error:#}");
                    cx.update(|cx| cx.quit());
                    return;
                }
            };
            host.set_usage_endpoint(usage_endpoint);
            host.set_version_source(move || {
                host_version(&executable, &server_folder, RELEASE_CHANNEL.dev_name())
            });
            if logind_kills_host {
                host.add_notice(HostNotice::LogindKillsHost);
            }
            let settings_subscription = cx.update(|cx| {
                host.set_continue_after_usage_limit(continue_after_usage_limit(cx));
                let host = host.clone();
                cx.observe_global::<SettingsStore>(move |cx| {
                    host.set_continue_after_usage_limit(continue_after_usage_limit(cx));
                })
            });
            cx.spawn({
                let host = host.clone();
                async move |cx| {
                    let reason = host.wait_for_exit(ExitRules::default()).await;
                    log::info!("exiting: {reason:?}");
                    // No other Host can listen here before this one exits and
                    // releases the lock. Without the socket, an `attach` from a
                    // client this Host drops starts the next Host instead of
                    // reaching this one as it exits.
                    if let Err(error) = std::fs::remove_file(&socket) {
                        log::warn!("couldn't remove the socket {socket:?}: {error}");
                    }
                    cx.update(|cx| cx.quit());
                }
            })
            .detach();
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        let (incoming, outgoing) = stream.split();
                        host.serve_client(ByteStreams::new(outgoing, incoming))
                            .detach();
                    }
                    Err(error) => {
                        log::error!("stopped accepting clients: {error}");
                        cx.update(|cx| cx.quit());
                        break;
                    }
                }
            }
            drop(settings_subscription);
        })
        .detach();
    });
    Ok(())
}

/// Read from the remote's own settings only, like the Host's agents.
fn continue_after_usage_limit(cx: &App) -> bool {
    let store = cx.global::<SettingsStore>();
    [SettingsFile::Server, SettingsFile::Default]
        .into_iter()
        .find_map(|file| {
            store
                .get_content_for_file(file)?
                .agent
                .as_ref()?
                .continue_after_usage_limit
        })
        .unwrap_or(true)
}

fn host_http_client(cx: &App) -> Result<Arc<dyn HttpClient>> {
    let proxy_url = ProxySettings::get_global(cx)
        .proxy_url()
        .or_else(http_client::read_proxy_from_env);
    let _guard = Tokio::handle(cx).enter();
    let http_client = ReqwestClient::proxy_and_user_agent(
        proxy_url,
        &format!(
            "Zed-Host/{} ({}; {})",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH
        ),
    )
    .context("starting the HTTP client")?;
    Ok(Arc::new(http_client))
}

fn init_logging_host(log_file: &Path) -> Result<()> {
    let log_file = RotatingLogFile::open(log_file).context("opening the Host's log")?;
    env_logger::Builder::new()
        .filter_level(log::LevelFilter::Info)
        .parse_default_env()
        .target(env_logger::Target::Pipe(Box::new(log_file)))
        .format(|buffer, record| {
            let mut log_record = LogRecord::new(record);
            log_record.message = std::borrow::Cow::Owned(format!("(host) {}", log_record.message));
            serde_json::to_writer(&mut *buffer, &log_record)?;
            buffer.write_all(b"\n")
        })
        .init();
    Ok(())
}

/// Takes the lock, or returns `None` when another Host is running. A Host that holds the lock
/// without accepting connections is exiting, after "restart when idle" say, so this waits for
/// it up to `timeout` rather than leave the `attach` that started this Host nothing to reach.
fn wait_for_lock(lock_file: &Path, socket: &Path, timeout: Duration) -> Result<Option<File>> {
    let started = std::time::Instant::now();
    loop {
        if let Some(lock) = lock_host(lock_file)? {
            return Ok(Some(lock));
        }
        if smol::block_on(UnixStream::connect(socket)).is_ok() || started.elapsed() > timeout {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Returns `None` while another Host holds the lock. The operating system releases it when the
/// Host exits, even if it crashes.
fn lock_host(lock_file: &Path) -> Result<Option<File>> {
    let file = File::options()
        .create(true)
        .write(true)
        .truncate(false)
        .open(lock_file)
        .with_context(|| format!("opening {lock_file:?}"))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("locking {lock_file:?}"))
        }
    }
}

/// Creates `folder` so that only the current user can open it, or checks that an existing one
/// is like that. Only the user may reach the Host's socket.
fn ensure_user_only_folder(folder: &Path) -> Result<()> {
    if let Some(parent) = folder.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("creating {parent:?}"))?;
    }
    user_only::create(folder).with_context(|| format!("creating {folder:?}"))?;
    anyhow::ensure!(
        user_only::is_user_only(folder).with_context(|| format!("checking {folder:?}"))?,
        "{folder:?} must be a folder only you can open ({}). Remove it and try again.",
        user_only::DESCRIPTION
    );
    Ok(())
}

#[cfg(unix)]
mod user_only {
    use anyhow::Result;
    use std::{
        os::unix::fs::{DirBuilderExt as _, MetadataExt as _},
        path::Path,
    };

    pub(super) const DESCRIPTION: &str = "mode 0700, owned by you";

    pub(super) fn create(folder: &Path) -> Result<()> {
        match std::fs::DirBuilder::new().mode(0o700).create(folder) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn is_user_only(folder: &Path) -> Result<bool> {
        let metadata = std::fs::symlink_metadata(folder)?;
        // SAFETY: geteuid has no preconditions and cannot fail.
        let user_id = unsafe { libc::geteuid() };
        Ok(metadata.is_dir() && metadata.uid() == user_id && metadata.mode() & 0o077 == 0)
    }
}

#[cfg(windows)]
mod user_only {
    use anyhow::{Context as _, Result};
    use std::{
        ffi::c_void,
        os::windows::ffi::OsStrExt as _,
        path::Path,
        ptr::{null_mut, read_unaligned},
    };
    use util::ResultExt as _;
    use windows::{
        Win32::{
            Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, ERROR_INSUFFICIENT_BUFFER, HANDLE},
            Security::{
                ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_REVISION, AddAccessAllowedAceEx,
                CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, EqualSid, GetAce,
                GetFileSecurityW, GetLengthSid, GetSecurityDescriptorControl,
                GetSecurityDescriptorDacl, GetSecurityDescriptorOwner, GetTokenInformation,
                InitializeAcl, InitializeSecurityDescriptor, OBJECT_INHERIT_ACE,
                OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
                SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR, SetSecurityDescriptorControl,
                SetSecurityDescriptorDacl, SetSecurityDescriptorOwner, TOKEN_QUERY, TOKEN_USER,
                TokenUser,
            },
            Storage::FileSystem::{CreateDirectoryW, FILE_ALL_ACCESS},
            System::Threading::{GetCurrentProcess, OpenProcessToken},
        },
        core::{BOOL, HRESULT, PCWSTR},
    };

    pub(super) const DESCRIPTION: &str =
        "owned by you, with an access list that grants only you access and inherits nothing";

    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
    const ACCESS_DENIED_ACE_TYPE: u8 = 1;
    const SECURITY_DESCRIPTOR_REVISION: u32 = 1;

    /// The current user's `TOKEN_USER`, in a buffer aligned for it.
    struct CurrentUser(Vec<u64>);

    impl CurrentUser {
        fn get() -> Result<Self> {
            let mut token = HANDLE::default();
            // SAFETY: `token` is a valid out pointer.
            unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
                .context("opening the process token")?;
            let token_user = read_token_user(token);
            // SAFETY: `token` was opened above and is closed once.
            unsafe { CloseHandle(token) }.log_err();
            Ok(Self(token_user.context("reading the current user")?))
        }

        fn sid(&self) -> PSID {
            // SAFETY: the buffer holds the TOKEN_USER that GetTokenInformation wrote.
            unsafe { (*self.0.as_ptr().cast::<TOKEN_USER>()).User.Sid }
        }
    }

    fn read_token_user(token: HANDLE) -> windows::core::Result<Vec<u64>> {
        let mut length = 0u32;
        // SAFETY: a null buffer of length 0 only asks for the needed length.
        if let Err(error) = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut length) }
            && error.code() != HRESULT::from_win32(ERROR_INSUFFICIENT_BUFFER.0)
        {
            return Err(error);
        }
        let mut buffer = vec![0u64; (length as usize).div_ceil(size_of::<u64>())];
        // SAFETY: the buffer is at least `length` bytes and aligned for TOKEN_USER.
        unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(buffer.as_mut_ptr().cast()),
                length,
                &mut length,
            )
        }?;
        Ok(buffer)
    }

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    pub(super) fn create(folder: &Path) -> Result<()> {
        let user = CurrentUser::get()?;
        let sid = user.sid();
        // SAFETY: every pointer passed below points into a live, large enough buffer.
        unsafe {
            let acl_length = size_of::<ACL>() + size_of::<ACCESS_ALLOWED_ACE>() - size_of::<u32>()
                + GetLengthSid(sid) as usize;
            let mut acl = vec![0u64; acl_length.div_ceil(size_of::<u64>())];
            let acl = acl.as_mut_ptr().cast::<ACL>();
            InitializeAcl(acl, acl_length as u32, ACL_REVISION)?;
            AddAccessAllowedAceEx(
                acl,
                ACL_REVISION,
                OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE,
                FILE_ALL_ACCESS.0,
                sid,
            )?;

            let mut descriptor = SECURITY_DESCRIPTOR::default();
            let descriptor = PSECURITY_DESCRIPTOR((&raw mut descriptor).cast());
            InitializeSecurityDescriptor(descriptor, SECURITY_DESCRIPTOR_REVISION)?;
            SetSecurityDescriptorOwner(descriptor, Some(sid), false)?;
            SetSecurityDescriptorDacl(descriptor, true, Some(acl), false)?;
            SetSecurityDescriptorControl(descriptor, SE_DACL_PROTECTED, SE_DACL_PROTECTED)?;
            let attributes = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor.0,
                bInheritHandle: false.into(),
            };
            let path = wide(folder);
            match CreateDirectoryW(PCWSTR(path.as_ptr()), Some(&attributes)) {
                Ok(()) => Ok(()),
                Err(error) if error.code() == HRESULT::from_win32(ERROR_ALREADY_EXISTS.0) => Ok(()),
                Err(error) => Err(error.into()),
            }
        }
    }

    pub(super) fn is_user_only(folder: &Path) -> Result<bool> {
        let user = CurrentUser::get()?;
        let path = wide(folder);
        let information = (OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION).0;
        // SAFETY: every pointer passed below points into a live, large enough buffer, and the
        // ACL and ACEs read are the ones GetFileSecurityW wrote into it.
        unsafe {
            let mut length = 0u32;
            if let Err(error) =
                GetFileSecurityW(PCWSTR(path.as_ptr()), information, None, 0, &mut length).ok()
                && error.code() != HRESULT::from_win32(ERROR_INSUFFICIENT_BUFFER.0)
            {
                return Err(error.into());
            }
            let mut buffer = vec![0u64; (length as usize).div_ceil(size_of::<u64>())];
            let descriptor = PSECURITY_DESCRIPTOR(buffer.as_mut_ptr().cast());
            GetFileSecurityW(
                PCWSTR(path.as_ptr()),
                information,
                Some(descriptor),
                length,
                &mut length,
            )
            .ok()?;

            let mut control = 0u16;
            let mut revision = 0u32;
            GetSecurityDescriptorControl(descriptor, &mut control, &mut revision)?;
            if control & SE_DACL_PROTECTED.0 == 0 {
                return Ok(false);
            }

            let mut owner = PSID::default();
            let mut defaulted = BOOL::default();
            GetSecurityDescriptorOwner(descriptor, &mut owner, &mut defaulted)?;
            if owner.0.is_null() || EqualSid(owner, user.sid()).is_err() {
                return Ok(false);
            }

            let mut present = BOOL::default();
            let mut acl: *mut ACL = null_mut();
            GetSecurityDescriptorDacl(descriptor, &mut present, &mut acl, &mut defaulted)?;
            // A missing access list grants everyone access.
            if !present.as_bool() || acl.is_null() {
                return Ok(false);
            }
            for index in 0..u32::from(read_unaligned(acl).AceCount) {
                let mut ace: *mut c_void = null_mut();
                GetAce(acl, index, &mut ace)?;
                match read_unaligned(ace.cast::<ACE_HEADER>()).AceType {
                    ACCESS_DENIED_ACE_TYPE => {}
                    ACCESS_ALLOWED_ACE_TYPE => {
                        let ace = ace.cast::<ACCESS_ALLOWED_ACE>();
                        let ace_sid = PSID((&raw mut (*ace).SidStart).cast());
                        if EqualSid(ace_sid, user.sid()).is_err() {
                            return Ok(false);
                        }
                    }
                    _ => return Ok(false),
                }
            }
            Ok(true)
        }
    }
}

pub(crate) fn execute_attach() -> Result<()> {
    env_logger::Builder::new()
        .filter_level(log::LevelFilter::Warn)
        .parse_default_env()
        .target(env_logger::Target::Stderr)
        .init();
    let paths = HostPaths::new();
    ensure_user_only_folder(&paths.folder)?;
    let stream = connect_or_start_host(&paths)?;
    smol::block_on(bridge(
        smol::Unblock::new(std::io::stdin()),
        smol::Unblock::new(std::io::stdout()),
        stream,
    ))
}

/// Connects to the running Host. When none is running, starts the newest `remote_server`
/// installed for this channel as the Host, whichever binary this is, so that an older Zed
/// connecting first can't bring an older Host back. A running Host is never restarted.
fn connect_or_start_host(paths: &HostPaths) -> Result<UnixStream> {
    if let Ok(stream) = smol::block_on(UnixStream::connect(&paths.socket)) {
        return Ok(stream);
    }
    let binary = match newest_server_binary(&server_folder(), RELEASE_CHANNEL.dev_name()) {
        Some(binary) => binary,
        None => std::env::current_exe().context("finding this binary")?,
    };
    log::info!("starting the Host from {binary:?}");
    spawn_host(&binary)?;

    let started = std::time::Instant::now();
    loop {
        match smol::block_on(UnixStream::connect(&paths.socket)) {
            Ok(stream) => return Ok(stream),
            Err(error) if started.elapsed() > HOST_START_TIMEOUT => {
                return Err(error).with_context(|| {
                    format!(
                        "the Host didn't start listening on {:?}; see {:?}",
                        paths.socket, paths.log_file
                    )
                });
            }
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// Where Zed installs `remote_server` binaries.
fn server_folder() -> PathBuf {
    paths::home_dir().join(paths::remote_server_dir_relative().as_std_path())
}

/// The newest `zed-remote-server-<channel>-<version>` in `folder`. Dev builds are all named
/// `build`.
fn newest_server_binary(folder: &Path, channel: &str) -> Option<PathBuf> {
    newest_server(folder, channel).map(|(_, path)| path)
}

/// The newest server binary for `channel` in `folder`, with its version (`None` for a dev build).
fn newest_server(folder: &Path, channel: &str) -> Option<(Option<semver::Version>, PathBuf)> {
    std::fs::read_dir(folder)
        .ok()?
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let version = server_binary_version(entry.file_name().to_str()?, channel)?;
            entry
                .file_type()
                .ok()?
                .is_file()
                .then(|| (version, entry.path()))
        })
        .max_by(|(left, _), (right, _)| left.cmp(right))
}

/// The version in a `zed-remote-server-<channel>-<version>` file name: `None` for other files,
/// `Some(None)` for a dev build.
fn server_binary_version(file_name: &str, channel: &str) -> Option<Option<semver::Version>> {
    let version = file_name.strip_prefix(&format!("zed-remote-server-{channel}-"))?;
    let version = if cfg!(windows) {
        version.strip_suffix(".exe")?
    } else {
        version
    };
    if version == "build" {
        Some(None)
    } else {
        Some(Some(semver::Version::parse(version).ok()?))
    }
}

/// The Host's version, and the newest one installed in `server_folder` for its channel when
/// that's newer: the binary a restarted Host would run. Versions come from the binaries' names,
/// so they compare the way `attach` picks the newest.
fn host_version(executable: &Path, server_folder: &Path, channel: &str) -> HostVersion {
    let own_version = executable
        .file_name()
        .and_then(OsStr::to_str)
        .and_then(|file_name| server_binary_version(file_name, channel))
        .flatten();
    let newer_installed_version = newest_server(server_folder, channel)
        .and_then(|(version, _)| version)
        .filter(|newest| own_version.as_ref().is_some_and(|own| newest > own));
    HostVersion {
        version: own_version
            .map(|version| version.to_string())
            .unwrap_or_else(|| env!("ZED_PKG_VERSION").to_string()),
        newer_installed_version: newer_installed_version.map(|version| version.to_string()),
    }
}

#[cfg(windows)]
fn spawn_host(binary: &Path) -> Result<()> {
    use smol::process::windows::CommandExt as _;
    // Detach from the console and break away from sshd's job so closing the SSH session
    // doesn't end the Host.
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    smol::process::Command::new(binary)
        .stdin(util::command::Stdio::null())
        .stdout(util::command::Stdio::null())
        .stderr(util::command::Stdio::null())
        .arg("host")
        .creation_flags(DETACHED_PROCESS | CREATE_BREAKAWAY_FROM_JOB)
        .spawn()
        .with_context(|| format!("starting the Host from {binary:?}"))?;
    Ok(())
}

#[cfg(not(windows))]
fn spawn_host(binary: &Path) -> Result<()> {
    util::command::new_command(binary)
        .stdin(util::command::Stdio::null())
        .stdout(util::command::Stdio::null())
        .stderr(util::command::Stdio::null())
        .arg("host")
        .spawn()
        .with_context(|| format!("starting the Host from {binary:?}"))?;
    Ok(())
}

/// Relays bytes between Zed and the Host until either side closes.
async fn bridge(
    zed_input: impl AsyncRead + Unpin,
    zed_output: impl AsyncWrite + Unpin,
    host: impl AsyncRead + AsyncWrite + Unpin,
) -> Result<()> {
    let (host_output, host_input) = host.split();
    let to_host = relay(zed_input, host_input).fuse();
    let to_zed = relay(host_output, zed_output).fuse();
    futures::pin_mut!(to_host, to_zed);
    futures::select! {
        result = to_host => result.context("relaying to the Host"),
        result = to_zed => result.context("relaying from the Host"),
    }
}

async fn relay(
    mut reader: impl AsyncRead + Unpin,
    mut writer: impl AsyncWrite + Unpin,
) -> std::io::Result<()> {
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            return Ok(());
        }
        writer.write_all(&buffer[..read]).await?;
        writer.flush().await?;
    }
}

/// Resolves agent launches for the Host with the agent server store, from this computer's server
/// settings only. Settings a client sends never reach it.
pub(crate) struct HostAgentLauncher {
    requests: mpsc::UnboundedSender<LaunchRequest>,
    executor: scheduler::BackgroundExecutor,
}

struct LaunchRequest {
    agent_id: host::AgentId,
    response: oneshot::Sender<Result<LaunchDescription>>,
}

impl HostAgentLauncher {
    /// `cli_environment` replaces the login shell environment agents are started with.
    pub(crate) fn new(
        fs: Arc<dyn Fs>,
        http_client: Arc<dyn HttpClient>,
        node_runtime: NodeRuntime,
        cli_environment: Option<HashMap<String, String>>,
        no_browser: bool,
        cx: &mut App,
    ) -> Self {
        let worktree_store =
            cx.new(|cx| WorktreeStore::local(false, fs.clone(), WorktreeIdCounter::get(cx)));
        let environment = cx.new(|cx| {
            ProjectEnvironment::new(cli_environment, worktree_store.downgrade(), None, true, cx)
        });
        let store = cx.new(|cx| {
            AgentServerStore::local_from_server_settings(
                node_runtime,
                fs,
                environment,
                http_client,
                cx,
            )
        });

        let (requests, mut incoming) = mpsc::unbounded::<LaunchRequest>();
        cx.spawn(async move |cx| {
            let _worktree_store = worktree_store;
            // An agent's installation stays leased from its latest launch until the Host exits.
            let leases = Rc::new(RefCell::new(
                HashMap::<host::AgentId, AgentInstallationLease>::default(),
            ));
            while let Some(LaunchRequest { agent_id, response }) = incoming.next().await {
                let command = resolve_agent_command(&store, &agent_id, no_browser, cx);
                let context_servers = cx.update(|cx| context_servers(cx));
                let leases = leases.clone();
                cx.spawn(async move |_| {
                    let result = command.await.map(|resolved| {
                        match resolved.installation_lease {
                            Some(lease) => leases.borrow_mut().insert(agent_id, lease),
                            None => leases.borrow_mut().remove(&agent_id),
                        };
                        launch_description(resolved.command, context_servers)
                    });
                    if response.send(result).is_err() {
                        log::debug!("the Host stopped waiting for an agent's command");
                    }
                })
                .detach();
            }
        })
        .detach();

        Self {
            requests,
            executor: cx.background_executor().scheduler_executor(),
        }
    }
}

impl AgentLauncher for HostAgentLauncher {
    fn resolve(&self, agent_id: &host::AgentId) -> BoxFuture<'static, Result<LaunchDescription>> {
        let (response, launch) = oneshot::channel();
        let request = LaunchRequest {
            agent_id: agent_id.clone(),
            response,
        };
        if self.requests.unbounded_send(request).is_err() {
            return futures::future::ready(Err(anyhow!("the Host's agent store has stopped")))
                .boxed();
        }
        async move {
            launch
                .await
                .map_err(|_| anyhow!("the Host's agent store has stopped"))?
        }
        .boxed()
    }

    fn start(&self, launch: &LaunchDescription) -> Result<AgentProcess> {
        AgentProcess::spawn(launch, &self.executor)
    }
}

fn resolve_agent_command(
    store: &Entity<AgentServerStore>,
    agent_id: &host::AgentId,
    no_browser: bool,
    cx: &mut AsyncApp,
) -> Task<Result<ResolvedAgentServerCommand>> {
    let agent_id = project::AgentId::new(agent_id.as_str().to_owned());
    store.update(cx, |store, cx| {
        let extra_env = launch_env(&agent_id, store.agent_source(&agent_id), no_browser, cx);
        match store.get_external_agent(&agent_id) {
            Some(agent) => agent.get_command(Vec::new(), extra_env, &mut cx.to_async()),
            None => Task::ready(Err(anyhow!(
                "the remote's settings have no agent `{agent_id}`"
            ))),
        }
    })
}

/// What Zed adds to an agent's environment when it launches the agent itself.
fn launch_env(
    agent_id: &project::AgentId,
    source: Option<ExternalAgentSource>,
    no_browser: bool,
    cx: &App,
) -> HashMap<String, String> {
    let mut env = HashMap::default();
    let proxy_url = ProxySettings::get_global(cx).proxy_url();
    if let Some(proxy_url) = &proxy_url {
        let variable = if proxy_url.scheme() == "https" {
            "HTTPS_PROXY"
        } else {
            "HTTP_PROXY"
        };
        env.insert(variable.to_owned(), proxy_url.to_string());
    }
    if let Some(no_proxy) = read_no_proxy_from_env() {
        env.insert("NO_PROXY".to_owned(), no_proxy);
    } else if proxy_url.is_some() {
        env.insert("NO_PROXY".to_owned(), "localhost,127.0.0.1".to_owned());
    }
    if no_browser {
        env.insert("NO_BROWSER".to_owned(), "1".to_owned());
    }
    if source == Some(ExternalAgentSource::Registry) {
        match agent_id.as_ref() {
            // Keeps a stray key in the environment from switching Claude to API billing.
            CLAUDE_AGENT_ID => {
                env.insert("ANTHROPIC_API_KEY".to_owned(), String::new());
            }
            GEMINI_ID => {
                env.insert("SURFACE".to_owned(), "zed".to_owned());
            }
            _ => {}
        }
    }
    env
}

fn launch_description(
    command: AgentServerCommand,
    context_servers: Vec<(Arc<str>, ContextServerSettingsContent)>,
) -> LaunchDescription {
    let env = command
        .env
        .unwrap_or_default()
        .into_iter()
        .collect::<BTreeMap<_, _>>();
    // The agent inherits the Host's environment under its own.
    let search_path = env
        .iter()
        .find(|(name, _)| {
            if cfg!(windows) {
                name.eq_ignore_ascii_case("PATH")
            } else {
                name.as_str() == "PATH"
            }
        })
        .map(|(_, value)| OsString::from(value))
        .or_else(|| std::env::var_os("PATH"));
    let mcp_servers = context_servers
        .into_iter()
        .filter_map(|(name, settings)| mcp_server(&name, settings, search_path.as_deref()))
        .collect();
    LaunchDescription {
        command: command.path,
        args: command.args,
        env,
        mcp_servers,
    }
}

/// The MCP servers this computer's server settings configure, sorted by name. The Host gives each
/// agent the ones its transports allow.
fn context_servers(cx: &App) -> Vec<(Arc<str>, ContextServerSettingsContent)> {
    let store = cx.global::<SettingsStore>();
    let mut content = store
        .get_content_for_file(SettingsFile::Default)
        .cloned()
        .unwrap_or_default();
    content.merge_from_option(store.get_content_for_file(SettingsFile::Server));
    let mut configured = content
        .project
        .context_servers
        .into_iter()
        .collect::<Vec<_>>();
    configured.sort_by(|(left, _), (right, _)| left.cmp(right));
    configured
}

/// Builds an MCP server the way Zed does for agents it launches. A stdio command that isn't an
/// absolute path, such as `npx`, is looked up on the agent's `search_path`.
fn mcp_server(
    name: &str,
    settings: ContextServerSettingsContent,
    search_path: Option<&OsStr>,
) -> Option<acp::McpServer> {
    match settings {
        ContextServerSettingsContent::Stdio {
            enabled: true,
            command,
            ..
        } => {
            let path = if command.path.is_absolute() {
                command.path
            } else {
                match which::which_in(&command.path, search_path, paths::home_dir()) {
                    Ok(path) => path,
                    Err(error) => {
                        log::warn!(
                            "leaving out MCP server `{name}`: couldn't find {:?} on the agent's PATH: {error}",
                            command.path
                        );
                        return None;
                    }
                }
            };
            let mut env = command
                .env
                .unwrap_or_default()
                .into_iter()
                .collect::<Vec<_>>();
            env.sort();
            Some(acp::McpServer::Stdio(
                acp::McpServerStdio::new(name, path).args(command.args).env(
                    env.into_iter()
                        .map(|(name, value)| acp::EnvVariable::new(name, value))
                        .collect(),
                ),
            ))
        }
        ContextServerSettingsContent::Http {
            enabled: true,
            url,
            headers,
            ..
        } => {
            let url = match url::Url::parse(&url) {
                Ok(url) => url,
                Err(error) => {
                    log::warn!("leaving out MCP server `{name}`: {error}");
                    return None;
                }
            };
            let mut headers = headers.into_iter().collect::<Vec<_>>();
            headers.sort();
            Some(acp::McpServer::Http(
                acp::McpServerHttp::new(name, url.to_string()).headers(
                    headers
                        .into_iter()
                        .map(|(name, value)| acp::HttpHeader::new(name, value))
                        .collect(),
                ),
            ))
        }
        ContextServerSettingsContent::Extension { enabled: true, .. } => {
            log::info!("leaving out MCP server `{name}`: the Host doesn't run extensions");
            None
        }
        _ => None,
    }
}

/// Whether systemd-logind will end the Host when the user's last session ends.
#[cfg(any(target_os = "linux", test))]
mod logind {
    /// `KillUserProcesses` on and no linger for the user. `config_files` are the contents of
    /// `logind.conf` and its drop-ins, in the order logind reads them.
    pub(super) fn kills_lingerless_user<'a>(
        config_files: impl IntoIterator<Item = &'a str>,
        user_lingers: bool,
    ) -> bool {
        if user_lingers {
            return false;
        }
        let mut kill_user_processes = false;
        for contents in config_files {
            let mut in_login_section = false;
            for line in contents.lines().map(str::trim) {
                if line.starts_with('[') {
                    in_login_section = line == "[Login]";
                } else if in_login_section
                    && let Some((key, value)) = line.split_once('=')
                    && key.trim() == "KillUserProcesses"
                    && let Some(value) = parse_boolean(value.trim())
                {
                    kill_user_processes = value;
                }
            }
        }
        kill_user_processes
    }

    fn parse_boolean(value: &str) -> Option<bool> {
        match value.to_ascii_lowercase().as_str() {
            "1" | "yes" | "y" | "true" | "t" | "on" => Some(true),
            "0" | "no" | "n" | "false" | "f" | "off" => Some(false),
            _ => None,
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn kills_host() -> bool {
        use std::path::{Path, PathBuf};

        if !Path::new("/run/systemd/system").exists() {
            return false;
        }
        let Some(user) = std::env::var_os("USER").or_else(|| std::env::var_os("LOGNAME")) else {
            return false;
        };
        let user_lingers = Path::new("/var/lib/systemd/linger").join(user).exists();

        let config_folders = ["/etc", "/run", "/usr/local/lib", "/usr/lib"]
            .map(|root| Path::new(root).join("systemd"));
        let main_file = config_folders
            .iter()
            .map(|folder| folder.join("logind.conf"))
            .find(|path| path.exists());
        // A drop-in in an earlier folder replaces one with the same name in a later folder.
        let mut drop_ins = std::collections::BTreeMap::<std::ffi::OsString, PathBuf>::new();
        for folder in config_folders.iter().rev() {
            let Ok(entries) = std::fs::read_dir(folder.join("logind.conf.d")) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path
                    .extension()
                    .is_some_and(|extension| extension == "conf")
                {
                    drop_ins.insert(entry.file_name(), path);
                }
            }
        }
        let config_files = main_file
            .into_iter()
            .chain(drop_ins.into_values())
            .filter_map(|path| std::fs::read_to_string(path).ok())
            .collect::<Vec<_>>();
        kills_lingerless_user(config_files.iter().map(String::as_str), user_lingers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::TryStreamExt as _;
    use gpui::{BorrowAppContext as _, TestAppContext};

    #[gpui::test]
    async fn host_launches_agents_from_the_remote_settings_only(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let mut store = SettingsStore::test(cx);
            // A per-window server holds what Zed sends it as user settings.
            store
                .set_user_settings(
                    r#"{"agent_servers": {
                        "shared": {"type": "custom", "command": "client-agent", "env": {"FROM_CLIENT": "1"}},
                        "client-only": {"type": "custom", "command": "client-only-agent"}
                    }}"#,
                    cx,
                )
                .expect("user settings");
            store
                .set_server_settings(
                    r#"{"agent_servers": {
                        "shared": {"type": "custom", "command": "remote-agent", "args": ["--acp"], "env": {"FROM_REMOTE": "1"}}
                    }}"#,
                    cx,
                )
                .expect("server settings");
            cx.set_global(store);
        });
        let launcher = cx.update(|cx| {
            HostAgentLauncher::new(
                fs::FakeFs::new(cx.background_executor().clone()),
                http_client::FakeHttpClient::with_404_response(),
                NodeRuntime::unavailable(),
                Some(HashMap::default()),
                true,
                cx,
            )
        });

        let launch = launcher
            .resolve(&host::AgentId::from("shared"))
            .await
            .expect("resolve an agent the remote's settings define");
        assert_eq!(launch.command, PathBuf::from("remote-agent"));
        assert_eq!(launch.args, ["--acp"]);
        assert_eq!(launch.env.get("FROM_REMOTE").map(String::as_str), Some("1"));
        assert_eq!(launch.env.get("FROM_CLIENT"), None);

        launcher
            .resolve(&host::AgentId::from("client-only"))
            .await
            .expect_err("an agent only the client's settings define");
    }

    #[gpui::test]
    async fn host_gives_agents_the_mcp_servers_of_the_remote_settings_only(
        cx: &mut TestAppContext,
    ) {
        let server_binary = std::env::temp_dir().join("remote-mcp-server");
        let agent_path = tempfile::tempdir().expect("create the agent's PATH folder");
        let tool = agent_path
            .path()
            .join(format!("mcp-tool{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&tool, "").expect("write a tool on the agent's PATH");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755))
                .expect("make the tool executable");
        }
        cx.update(|cx| {
            let mut store = SettingsStore::test(cx);
            store
                .set_user_settings(
                    &serde_json::json!({
                        "agent_servers": {"shared": {"type": "custom", "command": "client-agent"}},
                        "context_servers": {
                            "client-only": {"url": "https://client.example.com/mcp"}
                        },
                    })
                    .to_string(),
                    cx,
                )
                .expect("user settings");
            store
                .set_server_settings(
                    &serde_json::json!({
                        "agent_servers": {"shared": {
                            "type": "custom",
                            "command": "remote-agent",
                            "env": {"PATH": agent_path.path()},
                        }},
                        "context_servers": {
                            "remote-stdio": {
                                "command": server_binary,
                                "args": ["--serve"],
                                "env": {"TOKEN": "secret"},
                            },
                            "remote-http": {
                                "url": "https://remote.example.com/mcp",
                                "headers": {"Authorization": "Bearer token"},
                            },
                            "disabled": {"enabled": false, "url": "https://disabled.example.com"},
                            "on-path": {"command": "mcp-tool", "args": ["serve"]},
                            "not-installed": {"command": "not-installed-tool"},
                            "from-extension": {"source": "extension", "settings": {}},
                        },
                    })
                    .to_string(),
                    cx,
                )
                .expect("server settings");
            cx.set_global(store);
        });
        let launcher = cx.update(|cx| {
            HostAgentLauncher::new(
                fs::FakeFs::new(cx.background_executor().clone()),
                http_client::FakeHttpClient::with_404_response(),
                NodeRuntime::unavailable(),
                Some(HashMap::default()),
                true,
                cx,
            )
        });

        let launch = launcher
            .resolve(&host::AgentId::from("shared"))
            .await
            .expect("resolve the agent");
        assert_eq!(
            launch.mcp_servers,
            vec![
                acp::McpServer::Stdio(
                    acp::McpServerStdio::new("on-path", tool).args(vec!["serve".to_owned()]),
                ),
                acp::McpServer::Http(
                    acp::McpServerHttp::new("remote-http", "https://remote.example.com/mcp")
                        .headers(vec![acp::HttpHeader::new("Authorization", "Bearer token")]),
                ),
                acp::McpServer::Stdio(
                    acp::McpServerStdio::new("remote-stdio", server_binary)
                        .args(vec!["--serve".to_owned()])
                        .env(vec![acp::EnvVariable::new("TOKEN", "secret")]),
                ),
            ]
        );
    }

    #[gpui::test]
    fn continue_after_usage_limit_comes_from_the_remote_settings_only(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let mut store = SettingsStore::test(cx);
            store
                .set_user_settings(r#"{"agent": {"continue_after_usage_limit": false}}"#, cx)
                .expect("user settings");
            cx.set_global(store);
            assert!(continue_after_usage_limit(cx), "on by default");

            cx.update_global::<SettingsStore, _>(|store, cx| {
                store
                    .set_server_settings(r#"{"agent": {"continue_after_usage_limit": false}}"#, cx)
                    .expect("server settings");
            });
            assert!(!continue_after_usage_limit(cx));
        });
    }

    #[test]
    fn attach_starts_the_newest_installed_server_for_its_channel() {
        let folder = tempfile::tempdir().expect("create server folder");
        let suffix = if cfg!(windows) { ".exe" } else { "" };
        for name in [
            "zed-remote-server-stable-0.214.0",
            "zed-remote-server-stable-0.215.10",
            "zed-remote-server-stable-0.215.9",
            "zed-remote-server-preview-0.216.0",
        ] {
            std::fs::write(folder.path().join(format!("{name}{suffix}")), "")
                .expect("write binary");
        }
        std::fs::write(
            folder.path().join("zed-remote-server-stable-0.217.0.gz"),
            "",
        )
        .expect("write a download");

        assert_eq!(
            newest_server_binary(folder.path(), "stable"),
            Some(
                folder
                    .path()
                    .join(format!("zed-remote-server-stable-0.215.10{suffix}"))
            )
        );
        assert_eq!(newest_server_binary(folder.path(), "nightly"), None);
    }

    #[test]
    fn attach_starts_a_dev_build_server() {
        let folder = tempfile::tempdir().expect("create server folder");
        let suffix = if cfg!(windows) { ".exe" } else { "" };
        let binary = folder
            .path()
            .join(format!("zed-remote-server-dev-build{suffix}"));
        std::fs::write(&binary, "").expect("write binary");

        assert_eq!(newest_server_binary(folder.path(), "dev"), Some(binary));
    }

    #[test]
    fn host_reports_a_newer_installed_server_for_its_channel() {
        let folder = tempfile::tempdir().expect("create server folder");
        let suffix = if cfg!(windows) { ".exe" } else { "" };
        let binary = |name: &str| folder.path().join(format!("{name}{suffix}"));
        for name in [
            "zed-remote-server-stable-0.215.0",
            "zed-remote-server-stable-0.216.1",
            "zed-remote-server-preview-0.217.0",
        ] {
            std::fs::write(binary(name), "").expect("write binary");
        }

        assert_eq!(
            host_version(
                &binary("zed-remote-server-stable-0.215.0"),
                folder.path(),
                "stable"
            ),
            HostVersion {
                version: "0.215.0".into(),
                newer_installed_version: Some("0.216.1".into()),
            }
        );
        assert_eq!(
            host_version(
                &binary("zed-remote-server-stable-0.216.1"),
                folder.path(),
                "stable"
            ),
            HostVersion {
                version: "0.216.1".into(),
                newer_installed_version: None,
            }
        );

        std::fs::write(binary("zed-remote-server-dev-build"), "").expect("write binary");
        assert_eq!(
            host_version(&binary("zed-remote-server-dev-build"), folder.path(), "dev"),
            HostVersion {
                version: env!("ZED_PKG_VERSION").into(),
                newer_installed_version: None,
            },
            "dev builds all share one name, so none is newer"
        );
    }

    #[test]
    fn a_new_host_waits_for_an_exiting_one_to_release_the_lock() {
        let folder = tempfile::tempdir().expect("create host folder");
        let lock_file = folder.path().join("host.lock");
        let socket = folder.path().join("host.sock");
        let exiting = lock_host(&lock_file)
            .expect("lock")
            .expect("the exiting Host holds the lock");
        let exit = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(exiting);
        });

        assert!(
            wait_for_lock(&lock_file, &socket, Duration::from_secs(20))
                .expect("lock")
                .is_some()
        );
        exit.join().expect("exit");
    }

    #[test]
    fn a_new_host_leaves_a_listening_one_running() {
        let folder = tempfile::tempdir().expect("create host folder");
        let lock_file = folder.path().join("host.lock");
        let socket = folder.path().join("host.sock");
        let _running = lock_host(&lock_file)
            .expect("lock")
            .expect("the running Host holds the lock");
        let _listener = UnixListener::bind(&socket).expect("listen");

        assert!(
            wait_for_lock(&lock_file, &socket, Duration::from_secs(20))
                .expect("lock")
                .is_none()
        );
    }

    #[test]
    fn only_one_host_holds_the_lock() {
        let folder = tempfile::tempdir().expect("create host folder");
        let lock_file = folder.path().join("host.lock");

        let first = lock_host(&lock_file)
            .expect("lock")
            .expect("first Host gets the lock");
        assert!(lock_host(&lock_file).expect("lock").is_none());
        drop(first);
        assert!(lock_host(&lock_file).expect("lock").is_some());
    }

    #[test]
    fn host_folder_is_user_only() {
        let parent = tempfile::tempdir().expect("create parent folder");
        let folder = parent.path().join("host-stable");

        ensure_user_only_folder(&folder).expect("create the Host folder");
        ensure_user_only_folder(&folder).expect("reuse the Host folder");
        assert!(user_only::is_user_only(&folder).expect("check"));
    }

    #[test]
    fn host_refuses_a_folder_others_can_open() {
        let parent = tempfile::tempdir().expect("create parent folder");
        let folder = parent.path().join("host-stable");
        std::fs::create_dir(&folder).expect("create folder");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755))
                .expect("open folder to others");
        }

        ensure_user_only_folder(&folder).expect_err("refuse a shared folder");
    }

    #[test]
    fn bridge_relays_both_ways_until_the_host_closes() {
        let folder = tempfile::tempdir().expect("create socket folder");
        let socket = folder.path().join("host.sock");
        let listener = UnixListener::bind(&socket).expect("listen");

        smol::block_on(async {
            let host = smol::spawn(async move {
                let (mut stream, _) = listener.accept().await.expect("accept");
                let mut request = [0; 5];
                stream.read_exact(&mut request).await.expect("read request");
                assert_eq!(&request, b"ping\n");
                stream.write_all(b"pong\n").await.expect("write response");
            });
            let stream = UnixStream::connect(&socket).await.expect("connect");
            let zed_input = futures::io::Cursor::new(b"ping\n".to_vec())
                .chain(futures::stream::pending::<std::io::Result<Vec<u8>>>().into_async_read());
            let mut zed_output = Vec::new();

            bridge(zed_input, &mut zed_output, stream)
                .await
                .expect("bridge");
            host.await;
            assert_eq!(zed_output, b"pong\n");
        });
    }

    #[test]
    fn logind_check() {
        let debian_default = "[Login]\n#KillUserProcesses=no\n#KillExcludeUsers=root\n";
        let kills = "[Login]\nKillUserProcesses=yes\n";
        let keeps = "[Login]\nKillUserProcesses=no\n";
        let other_section = "[Other]\nKillUserProcesses=yes\n";

        assert!(!logind::kills_lingerless_user([debian_default], false));
        assert!(logind::kills_lingerless_user([kills], false));
        assert!(!logind::kills_lingerless_user([kills], true));
        assert!(logind::kills_lingerless_user(
            [debian_default, kills],
            false
        ));
        assert!(!logind::kills_lingerless_user([kills, keeps], false));
        assert!(!logind::kills_lingerless_user([other_section], false));
        assert!(logind::kills_lingerless_user(
            ["[Login]\n  KillUserProcesses = on  \n"],
            false
        ));
    }
}
