use anyhow::{Context as _, Result, anyhow, bail};
use gpui::{App, AppContext as _, Task};
use serde::Deserialize;
use std::{
    io,
    net::{IpAddr, Ipv4Addr},
    path::PathBuf,
    process::Output,
};

use crate::tailscale_admin::{self, AuthKey, OAuthClient};

/// Everything the Host needs from Tailscale: this computer's state, and the
/// tailnet admin operations it runs with the user's OAuth client. The Host
/// depends only on this interface, so tests replace it with [`FakeTailscale`].
pub trait Tailscale: Send + Sync + 'static {
    /// Reads this computer's Tailscale state.
    fn status(&self, cx: &App) -> Task<Result<TailscaleStatus>>;

    /// The tailnet device at `address`.
    fn device_at(&self, address: IpAddr, cx: &App) -> Task<Result<TailnetDevice>>;

    /// Creates an auth key for one phone: single-use, pre-approved, tagged
    /// [`PAIRED_DEVICE_TAG`](crate::PAIRED_DEVICE_TAG), not ephemeral, and
    /// expiring as soon as Tailscale allows.
    fn create_auth_key(&self, client: &OAuthClient, cx: &App) -> Task<Result<AuthKey>>;

    /// Deletes an auth key. A key that's already gone counts as deleted.
    fn delete_auth_key(&self, client: &OAuthClient, key_id: &str, cx: &App) -> Task<Result<()>>;

    /// Removes a device from the tailnet. A device that's already gone counts
    /// as removed.
    fn delete_device(&self, client: &OAuthClient, device_id: &str, cx: &App) -> Task<Result<()>>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TailscaleStatus {
    NotInstalled,
    /// Tailscale is installed, but its service isn't running or isn't connected.
    NotRunning,
    NeedsLogin,
    Running(TailnetIdentity),
}

/// A device on the tailnet, as the Host sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TailnetDevice {
    /// The admin API's ID of the device.
    pub id: String,
    /// Its ACL tags, such as [`PAIRED_DEVICE_TAG`](crate::PAIRED_DEVICE_TAG).
    pub tags: Vec<String>,
}

/// How this computer appears on the tailnet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TailnetIdentity {
    pub host_name: String,
    pub ipv4: Ipv4Addr,
    /// Set only when the tailnet has MagicDNS turned on.
    pub magic_dns_name: Option<String>,
}

/// The real Tailscale: this computer's state comes from the `tailscale`
/// command-line tool, which every Tailscale installation includes, and admin
/// operations go to Tailscale's API through Zed's HTTP client.
pub struct SystemTailscale;

impl Tailscale for SystemTailscale {
    fn status(&self, cx: &App) -> Task<Result<TailscaleStatus>> {
        cx.background_spawn(async move {
            let Some(output) = run_cli(&["status", "--json", "--peers=false"]).await? else {
                return Ok(TailscaleStatus::NotInstalled);
            };
            // `status --json` prints JSON in every backend state. It fails
            // only when it can't reach the Tailscale service.
            if !output.status.success() {
                return Ok(TailscaleStatus::NotRunning);
            }
            parse_status(&output.stdout)
        })
    }

    fn device_at(&self, address: IpAddr, cx: &App) -> Task<Result<TailnetDevice>> {
        cx.background_spawn(async move {
            let address = address.to_string();
            let Some(output) = run_cli(&["whois", "--json", &address]).await? else {
                bail!("Tailscale isn't installed");
            };
            if !output.status.success() {
                bail!(
                    "`tailscale whois {address}` failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            parse_whois(&output.stdout)
        })
    }

    fn create_auth_key(&self, client: &OAuthClient, cx: &App) -> Task<Result<AuthKey>> {
        let http_client = cx.http_client();
        let client = client.clone();
        cx.background_spawn(async move {
            tailscale_admin::create_auth_key(http_client.as_ref(), &client).await
        })
    }

    fn delete_auth_key(&self, client: &OAuthClient, key_id: &str, cx: &App) -> Task<Result<()>> {
        let http_client = cx.http_client();
        let client = client.clone();
        let key_id = key_id.to_string();
        cx.background_spawn(async move {
            tailscale_admin::delete_auth_key(http_client.as_ref(), &client, &key_id).await
        })
    }

    fn delete_device(&self, client: &OAuthClient, device_id: &str, cx: &App) -> Task<Result<()>> {
        let http_client = cx.http_client();
        let client = client.clone();
        let device_id = device_id.to_string();
        cx.background_spawn(async move {
            tailscale_admin::delete_device(http_client.as_ref(), &client, &device_id).await
        })
    }
}

fn cli_candidates() -> Vec<PathBuf> {
    let mut candidates = vec![PathBuf::from("tailscale")];
    // GUI apps don't always inherit the shell's PATH, so also try the
    // locations Tailscale's installers use.
    #[cfg(target_os = "windows")]
    if let Some(program_files) = std::env::var_os("ProgramFiles") {
        candidates.push(
            PathBuf::from(program_files)
                .join("Tailscale")
                .join("tailscale.exe"),
        );
    }
    #[cfg(target_os = "macos")]
    candidates.extend(
        [
            "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
            "/opt/homebrew/bin/tailscale",
            "/usr/local/bin/tailscale",
        ]
        .map(PathBuf::from),
    );
    candidates
}

/// Runs the first Tailscale CLI that exists. Returns `None` when there's none.
async fn run_cli(args: &[&str]) -> Result<Option<Output>> {
    for program in cli_candidates() {
        match util::command::new_command(&program)
            .args(args)
            .output()
            .await
        {
            Ok(output) => return Ok(Some(output)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("running {}", program.display()));
            }
        }
    }
    Ok(None)
}

// Field names are the Go field names in Tailscale's `ipnstate.Status`.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct StatusJson {
    backend_state: String,
    #[serde(rename = "Self")]
    self_node: Option<SelfNodeJson>,
    current_tailnet: Option<CurrentTailnetJson>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SelfNodeJson {
    #[serde(default)]
    host_name: String,
    #[serde(rename = "DNSName", default)]
    dns_name: String,
    #[serde(rename = "TailscaleIPs", default)]
    tailscale_ips: Option<Vec<IpAddr>>,
}

#[derive(Deserialize)]
struct CurrentTailnetJson {
    #[serde(rename = "MagicDNSEnabled", default)]
    magic_dns_enabled: bool,
}

pub(crate) fn parse_status(json: &[u8]) -> Result<TailscaleStatus> {
    let status: StatusJson =
        serde_json::from_slice(json).context("parsing `tailscale status --json`")?;
    match status.backend_state.as_str() {
        "Running" => {}
        "NeedsLogin" | "NeedsMachineAuth" => return Ok(TailscaleStatus::NeedsLogin),
        _ => return Ok(TailscaleStatus::NotRunning),
    }

    let self_node = status
        .self_node
        .ok_or_else(|| anyhow!("Tailscale is running but didn't describe this computer"))?;
    let ipv4 = self_node
        .tailscale_ips
        .unwrap_or_default()
        .into_iter()
        .find_map(|address| match address {
            IpAddr::V4(address) => Some(address),
            IpAddr::V6(_) => None,
        })
        .ok_or_else(|| anyhow!("this computer has no IPv4 address on the tailnet"))?;

    let dns_name = self_node.dns_name.trim_end_matches('.').to_string();
    let magic_dns_enabled = status
        .current_tailnet
        .is_some_and(|tailnet| tailnet.magic_dns_enabled);
    let magic_dns_name = (magic_dns_enabled && !dns_name.is_empty()).then(|| dns_name.clone());
    let host_name = if self_node.host_name.is_empty() {
        dns_name.split('.').next().unwrap_or_default().to_string()
    } else {
        self_node.host_name
    };

    Ok(TailscaleStatus::Running(TailnetIdentity {
        host_name,
        ipv4,
        magic_dns_name,
    }))
}

// `tailscale whois --json` prints an `apitype.WhoIsResponse`. A node's
// `StableID` is the ID the admin API prefers for devices.
#[derive(Deserialize)]
struct WhoIsJson {
    #[serde(rename = "Node")]
    node: WhoIsNodeJson,
}

#[derive(Deserialize)]
struct WhoIsNodeJson {
    #[serde(rename = "StableID")]
    stable_id: String,
    #[serde(rename = "Tags", default)]
    tags: Option<Vec<String>>,
}

pub(crate) fn parse_whois(json: &[u8]) -> Result<TailnetDevice> {
    let whois: WhoIsJson =
        serde_json::from_slice(json).context("parsing `tailscale whois --json`")?;
    if whois.node.stable_id.is_empty() {
        bail!("Tailscale didn't give the device's ID");
    }
    Ok(TailnetDevice {
        id: whois.node.stable_id,
        tags: whois.node.tags.unwrap_or_default(),
    })
}

#[cfg(any(test, feature = "test-support"))]
pub struct FakeTailscale {
    status: parking_lot::Mutex<TailscaleStatus>,
    tailnet: parking_lot::Mutex<FakeTailnet>,
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
struct FakeTailnet {
    oauth_client: Option<OAuthClient>,
    devices: Vec<(IpAddr, TailnetDevice)>,
    auth_keys: Vec<AuthKey>,
    created_auth_keys: usize,
}

#[cfg(any(test, feature = "test-support"))]
impl FakeTailscale {
    pub fn new(status: TailscaleStatus) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            status: parking_lot::Mutex::new(status),
            tailnet: Default::default(),
        })
    }

    pub fn set_status(&self, status: TailscaleStatus) {
        *self.status.lock() = status;
    }

    /// The one OAuth client the tailnet accepts. Admin operations with any
    /// other fail.
    pub fn set_oauth_client(&self, client: OAuthClient) {
        self.tailnet.lock().oauth_client = Some(client);
    }

    /// Puts a device with ACL tags `tags` on the tailnet at `address`.
    pub fn add_device(&self, address: IpAddr, device_id: &str, tags: &[&str]) {
        self.tailnet.lock().devices.push((
            address,
            TailnetDevice {
                id: device_id.to_string(),
                tags: tags.iter().map(ToString::to_string).collect(),
            },
        ));
    }

    /// The IDs of the devices on the tailnet.
    pub fn devices(&self) -> Vec<String> {
        self.tailnet
            .lock()
            .devices
            .iter()
            .map(|(_, device)| device.id.clone())
            .collect()
    }

    /// The auth keys that exist and haven't been deleted.
    pub fn auth_keys(&self) -> Vec<AuthKey> {
        self.tailnet.lock().auth_keys.clone()
    }

    pub fn created_auth_key_count(&self) -> usize {
        self.tailnet.lock().created_auth_keys
    }

    fn check_client(&self, client: &OAuthClient) -> Result<()> {
        if self.tailnet.lock().oauth_client.as_ref() != Some(client) {
            bail!(
                "Tailscale rejected the OAuth client. Check its ID and secret (401 Unauthorized)"
            );
        }
        Ok(())
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Tailscale for FakeTailscale {
    fn status(&self, _cx: &App) -> Task<Result<TailscaleStatus>> {
        Task::ready(Ok(self.status.lock().clone()))
    }

    fn device_at(&self, address: IpAddr, _cx: &App) -> Task<Result<TailnetDevice>> {
        let device = self
            .tailnet
            .lock()
            .devices
            .iter()
            .find(|(device_address, _)| *device_address == address)
            .map(|(_, device)| device.clone());
        Task::ready(device.ok_or_else(|| anyhow!("no device on the tailnet has {address}")))
    }

    fn create_auth_key(&self, client: &OAuthClient, _cx: &App) -> Task<Result<AuthKey>> {
        if let Err(error) = self.check_client(client) {
            return Task::ready(Err(error));
        }
        let mut tailnet = self.tailnet.lock();
        tailnet.created_auth_keys += 1;
        let id = format!("k{}CNTRL", tailnet.created_auth_keys);
        let key = AuthKey {
            key: format!("tskey-auth-{id}-secret"),
            id,
        };
        tailnet.auth_keys.push(key.clone());
        Task::ready(Ok(key))
    }

    fn delete_auth_key(&self, client: &OAuthClient, key_id: &str, _cx: &App) -> Task<Result<()>> {
        if let Err(error) = self.check_client(client) {
            return Task::ready(Err(error));
        }
        self.tailnet.lock().auth_keys.retain(|key| key.id != key_id);
        Task::ready(Ok(()))
    }

    fn delete_device(&self, client: &OAuthClient, device_id: &str, _cx: &App) -> Task<Result<()>> {
        if let Err(error) = self.check_client(client) {
            return Task::ready(Err(error));
        }
        self.tailnet
            .lock()
            .devices
            .retain(|(_, existing)| existing.id != device_id);
        Task::ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn running_status_gives_the_tailnet_identity() {
        let json = br#"{
            "Version": "1.80.0",
            "BackendState": "Running",
            "TailscaleIPs": ["fd7a:115c:a1e0::1", "100.101.102.103"],
            "Self": {
                "ID": "nAbCdEf1CNTRL",
                "HostName": "studio",
                "DNSName": "studio.tail1234.ts.net.",
                "OS": "windows",
                "TailscaleIPs": ["fd7a:115c:a1e0::1", "100.101.102.103"],
                "Online": true
            },
            "CurrentTailnet": {
                "Name": "example.com",
                "MagicDNSSuffix": "tail1234.ts.net",
                "MagicDNSEnabled": true
            }
        }"#;

        assert_eq!(
            parse_status(json).unwrap(),
            TailscaleStatus::Running(TailnetIdentity {
                host_name: "studio".into(),
                ipv4: Ipv4Addr::new(100, 101, 102, 103),
                magic_dns_name: Some("studio.tail1234.ts.net".into()),
            })
        );
    }

    #[test]
    fn magic_dns_name_is_left_out_when_magic_dns_is_off() {
        let json = br#"{
            "BackendState": "Running",
            "Self": {
                "HostName": "studio",
                "DNSName": "studio.tail1234.ts.net.",
                "TailscaleIPs": ["100.101.102.103"]
            },
            "CurrentTailnet": { "MagicDNSEnabled": false }
        }"#;

        let TailscaleStatus::Running(identity) = parse_status(json).unwrap() else {
            panic!("expected a running status");
        };
        assert_eq!(identity.magic_dns_name, None);
    }

    #[test]
    fn signed_out_and_stopped_states() {
        let needs_login =
            br#"{ "BackendState": "NeedsLogin", "Self": null, "CurrentTailnet": null }"#;
        assert_eq!(
            parse_status(needs_login).unwrap(),
            TailscaleStatus::NeedsLogin
        );

        let stopped = br#"{ "BackendState": "Stopped", "Self": { "TailscaleIPs": null } }"#;
        assert_eq!(parse_status(stopped).unwrap(), TailscaleStatus::NotRunning);
    }

    #[test]
    fn whois_gives_the_devices_stable_id_and_tags() {
        let json = br#"{
            "Node": {
                "ID": 123456789,
                "StableID": "nPhone1CNTRL",
                "Name": "pixel.tail1234.ts.net.",
                "Addresses": ["100.90.1.2/32"],
                "Tags": ["tag:zed-paired-device"]
            },
            "UserProfile": { "ID": 1 }
        }"#;

        assert_eq!(
            parse_whois(json).unwrap(),
            TailnetDevice {
                id: "nPhone1CNTRL".into(),
                tags: vec!["tag:zed-paired-device".into()],
            }
        );

        let untagged = br#"{ "Node": { "StableID": "nLaptopCNTRL" } }"#;
        assert_eq!(parse_whois(untagged).unwrap().tags, Vec::<String>::new());
    }
}
