use anyhow::{Context as _, Result, anyhow};
use gpui::{App, AppContext as _, Task};
use serde::Deserialize;
use std::{
    io,
    net::{IpAddr, Ipv4Addr},
    path::PathBuf,
    process::Output,
};

/// Everything the Host needs from Tailscale. The Host depends only on this
/// interface, so tests replace it with [`FakeTailscale`].
pub trait Tailscale: Send + Sync + 'static {
    /// Reads this computer's Tailscale state.
    fn status(&self, cx: &App) -> Task<Result<TailscaleStatus>>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TailscaleStatus {
    NotInstalled,
    /// Tailscale is installed, but its service isn't running or isn't connected.
    NotRunning,
    NeedsLogin,
    Running(TailnetIdentity),
}

/// How this computer appears on the tailnet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TailnetIdentity {
    pub host_name: String,
    pub ipv4: Ipv4Addr,
    /// Set only when the tailnet has MagicDNS turned on.
    pub magic_dns_name: Option<String>,
}

/// Reads this computer's state from the `tailscale` command-line tool, which
/// every Tailscale installation includes.
pub struct TailscaleCli;

impl Tailscale for TailscaleCli {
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

#[cfg(any(test, feature = "test-support"))]
pub struct FakeTailscale {
    status: parking_lot::Mutex<TailscaleStatus>,
}

#[cfg(any(test, feature = "test-support"))]
impl FakeTailscale {
    pub fn new(status: TailscaleStatus) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            status: parking_lot::Mutex::new(status),
        })
    }

    pub fn set_status(&self, status: TailscaleStatus) {
        *self.status.lock() = status;
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Tailscale for FakeTailscale {
    fn status(&self, _cx: &App) -> Task<Result<TailscaleStatus>> {
        Task::ready(Ok(self.status.lock().clone()))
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
}
