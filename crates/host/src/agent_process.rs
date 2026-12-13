use agent_client_protocol::{ByteStreams, Client, ConnectTo, DynConnectTo, v2::schema as acp};
use anyhow::{Context as _, Result};
use futures::{AsyncBufReadExt as _, future::BoxFuture, io::BufReader};
use scheduler::BackgroundExecutor;
use serde::{Deserialize, Serialize};
use std::{any::Any, collections::BTreeMap, fmt, path::PathBuf, process::Stdio, sync::Arc};
use util::{ResultExt as _, process::Child, shell::Shell, shell_builder::ShellBuilder};

/// The id an agent has in the agent server settings, such as `claude-acp`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AgentId(Arc<str>);

impl AgentId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for AgentId {
    fn from(id: &str) -> Self {
        Self(id.into())
    }
}

impl fmt::Display for AgentId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// How the Host starts an agent, resolved from the settings of the computer
/// the Host runs on, never from settings a client sends.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct LaunchDescription {
    pub command: PathBuf,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// Given to every session the Host creates on the agent, in place of the
    /// MCP servers the client asks for.
    pub mcp_servers: Vec<acp::McpServer>,
}

impl LaunchDescription {
    /// The MCP servers an agent that answered `initialize_response` can
    /// take, as `mcpServers`. Like Zed, it leaves out a transport the agent
    /// doesn't advertise.
    pub(crate) fn mcp_servers_for(
        &self,
        initialize_response: &serde_json::Value,
    ) -> serde_json::Result<serde_json::Value> {
        let supports = |transport: &str| {
            initialize_response
                .pointer(&format!("/capabilities/session/mcp/{transport}"))
                .is_some_and(|capability| !capability.is_null())
        };
        let servers = self
            .mcp_servers
            .iter()
            .filter(|server| match server {
                acp::McpServer::Stdio(_) => supports("stdio"),
                acp::McpServer::Http(_) => supports("http"),
                _ => false,
            })
            .collect::<Vec<_>>();
        serde_json::to_value(servers)
    }
}

impl fmt::Debug for LaunchDescription {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Environment values and MCP server settings often hold secrets.
        formatter
            .debug_struct("LaunchDescription")
            .field("command", &self.command)
            .field("args", &self.args)
            .field("env", &self.env.keys().collect::<Vec<_>>())
            .field("mcp_servers", &self.mcp_servers.len())
            .finish()
    }
}

/// Starts agents for the Host. `remote_server` implements it with its agent
/// server store; tests implement it with in-memory agents.
pub trait AgentLauncher: Send + Sync + 'static {
    /// Resolves the agent's launch from this computer's settings, installing
    /// the agent first if needed.
    fn resolve(&self, agent_id: &AgentId) -> BoxFuture<'static, Result<LaunchDescription>>;

    /// Starts the agent. Implementations that run a real process can use
    /// [`AgentProcess::spawn`].
    fn start(&self, launch: &LaunchDescription) -> Result<AgentProcess>;
}

/// A started agent: the transport the Host speaks ACP over, and whatever
/// must stay alive while the agent runs.
pub struct AgentProcess {
    pub(crate) transport: DynConnectTo<Client>,
    pub(crate) keep_alive: Box<dyn Any + Send>,
}

impl AgentProcess {
    /// `keep_alive` is dropped when the Host stops using the agent, such as
    /// a guard that kills the process or an installation lease.
    pub fn new(transport: impl ConnectTo<Client>, keep_alive: impl Any + Send) -> Self {
        Self {
            transport: DynConnectTo::new(transport),
            keep_alive: Box::new(keep_alive),
        }
    }

    /// Runs `launch` as a child process that speaks ACP over its stdio. The
    /// process is killed when the Host drops it.
    pub fn spawn(launch: &LaunchDescription, executor: &BackgroundExecutor) -> Result<Self> {
        let mut command = ShellBuilder::new(&Shell::System, cfg!(windows))
            .non_interactive()
            .literal_args()
            .build_std_command(Some(launch.command.display().to_string()), &launch.args);
        command.envs(&launch.env);
        let mut child = Child::spawn(command, Stdio::piped(), Stdio::piped(), Stdio::piped())
            .with_context(|| format!("starting agent {}", launch.command.display()))?;
        let stdin = child.stdin.take().context("taking the agent's stdin")?;
        let stdout = child.stdout.take().context("taking the agent's stdout")?;
        let stderr = child.stderr.take().context("taking the agent's stderr")?;
        executor
            .spawn(async move {
                let mut stderr = BufReader::new(stderr);
                let mut line = String::new();
                while let Ok(bytes_read) = stderr.read_line(&mut line).await
                    && bytes_read > 0
                {
                    log::warn!("agent stderr: {}", line.trim_end_matches(['\n', '\r']));
                    line.clear();
                }
            })
            .detach();
        Ok(Self::new(
            ByteStreams::new(stdin, stdout),
            KillOnDrop(child),
        ))
    }
}

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        self.0.kill().log_err();
    }
}
