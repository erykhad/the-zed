---
title: Agents - Zed
description: Install and use ACP-integrated agents such as Claude, Codex, OpenCode, Copilot, Cursor, and Pi Coding Agent in Zed.
---

# Agents

Agents are agents that integrate with Zed through the [Agent Client Protocol (ACP)](https://agentclientprotocol.com). Zed hosts the thread in the [Agent Panel](./agent-panel.md) and [Threads Sidebar](./parallel-agents.md#threads-sidebar), while the agent usually owns its own runtime, auth, model selection, tools, and native configuration.

Use [Terminal Threads](./terminal-threads.md) instead when you want to run a CLI or TUI directly in a terminal-backed thread.

Agents run through their own process and provider relationship. Billing, legal terms, retention, and data handling are between you and the agent provider. Zed does not charge for agents.

For what Zed itself sends, see [AI Privacy](./privacy-and-security.md).

## Install from the ACP Registry {#registry}

The ACP Registry is the primary way to install common agents in Zed.

Open the registry with {#action zed::AcpRegistry}, or open [Agent Settings](./agent-settings.md) with {#action agent::OpenSettings}, go to the **Agents** page, click `Add Agent`, and choose `Install from Registry`.

After installation, the agent appears in the new-thread menu in the Agent Panel and Threads Sidebar.

## Remove an Agent {#remove-agent}

Open [Agent Settings](./agent-settings.md) with {#action agent::OpenSettings} and select **Agents**. Click the trash icon beside the agent. Its tooltip is `Remove Registry Agent` or `Remove Custom Agent`, depending on how the agent was added.

This removes the agent's entry from `agent_servers` in your Zed settings. It does not uninstall the agent's own tools or sign you out of its provider. Downloaded packages can remain on disk after removal.

## Common Agents {#common-agents}

Common agents include:

- Claude
- Codex
- OpenCode
- Copilot
- Cursor
- Pi Coding Agent

This list is curated, not exhaustive. Open the ACP Registry in Zed for the current list of available agents.

For company-specific setup paths, including Claude, Codex, Gemini, OpenCode, Copilot, Cursor, Pi, and Poolside, see [AI by Company](./by-company.md).

## Claude Agent {#claude-agent}

Use Claude Agent when you want Claude running as an ACP-integrated agent in Zed.

Install Claude Agent from the [ACP Registry](#registry), then start a Claude Agent thread from the Agent Panel or Threads Sidebar. Claude Agent owns its own authentication and billing.

To choose your billing method, open a Claude Agent thread, run `/login`, and authenticate with an API key or with Claude Code where supported. Claude-specific files such as `CLAUDE.md` may be read by Claude Agent directly.

### Usage Limits {#claude-usage-limits}

When a claude.ai usage limit stops a Claude Agent thread, Zed continues the thread on its own once the limit resets, as Claude Code does in a terminal. About a minute and a half after the reset, it sends the message Claude Code sends: "Your claude.ai usage limit has reset. Continue the task you were working on when the limit was reached; do not repeat work that is already complete." For a local thread, Zed has to stay open until then. In a remote project the remote's Host continues the thread, so Zed can be closed; until then the thread's row in the sidebar shows "Waiting for usage reset" and when it continues. If the Host can't find out when the limit resets, the row shows "reset time unknown" and the thread won't continue on its own.

The thread shows when it will continue. Click **Don't Continue**, dismiss the message, or send a message of your own to stop it. For a remote thread, **Don't Continue** and dismissing the message stop the thread in the Host, which also pauses its queued messages. If the limit stops the thread again right away, Zed gives up after two tries until you send a message yourself.

Claude Agent reports the reset time when a turn runs into the limit. When a turn starts at the limit, Zed takes the reset time from the [Claude Code usage](../reference/all-settings.md#status-bar) shown in the status bar, so turning that off means such a thread won't continue on its own.

To turn this off, set `agent.continue_after_usage_limit` to `false`. For remote threads, set it in the server settings on the remote, which is where the Host reads it.

## Codex {#codex-cli}

Use Codex when you want Codex running as an ACP-integrated agent in Zed.

Install Codex from the [ACP Registry](#registry), then start a Codex thread from the Agent Panel or Threads Sidebar. Codex owns its own authentication and billing.

Codex may support ChatGPT login, Codex API keys, OpenAI API keys, or Codex-native configuration depending on the installed version and environment. To change authentication, use the Codex thread's native login/logout flow.

## Gemini CLI {#gemini-cli}

Use Gemini CLI when you want Gemini running as an ACP-integrated agent in Zed.

Install Gemini CLI from the [ACP Registry](#registry), then start a Gemini CLI thread from the Agent Panel or Threads Sidebar. Gemini CLI owns its own authentication and may prompt you to log in with Google, Vertex AI, or another Gemini-supported flow.

If `GEMINI_API_KEY` or `GOOGLE_AI_API_KEY` is available to the agent process, Gemini CLI uses that key. Otherwise, if you have configured an API key for Zed's Google AI provider, Zed passes that key to Gemini CLI as `GEMINI_API_KEY`.

## OpenCode {#opencode}

Use OpenCode when you want OpenCode running as an ACP-integrated agent in Zed.

Install OpenCode from the [ACP Registry](#registry), then start an OpenCode thread from the Agent Panel or Threads Sidebar. OpenCode owns its own auth, model selection, and subscription behavior.

## Copilot {#copilot}

Use Copilot agents where available when you want Copilot running as an ACP-integrated agent in Zed.

Copilot agent auth is owned by the Copilot integration. To use Copilot for edit prediction, see [Edit Prediction](./edit-prediction.md).

## Cursor {#cursor}

Use Cursor agents where available when you want Cursor running as an ACP-integrated agent in Zed.

Cursor only speaks ACP v1, so in a remote project Zed starts it directly instead of in the remote's Host, and its threads stop when Zed disconnects or quits.

## Pi Coding Agent {#pi}

Use Pi Coding Agent when you want Pi running as an ACP-integrated agent in Zed.

Pi is an agent harness. Configure any provider auth, subscriptions, tools, or model choices in Pi.

## Poolside {#poolside}

Use Poolside when you want Poolside running as an ACP-integrated agent in Zed.

Install Poolside from the [ACP Registry](#registry), then start a Poolside thread from the Agent Panel or Threads Sidebar. If you haven't authenticated yet, the thread offers `Log in to Poolside`, which runs `pool login` in a terminal. Authentication and model selection are configured through Poolside, not Zed.

To configure Poolside from the terminal instead, install the [Poolside Agent CLI](https://github.com/poolsideai/pool), then run:

```sh
pool acp setup --editor zed
```

This command always writes to `~/.config/zed/settings.json`, which is Zed's settings file on macOS and on Linux without a custom `XDG_CONFIG_HOME`. On Windows, or with a custom config directory, install from the registry or use the manual configuration below instead. You do not need to restart Zed. It detects the settings change automatically. Select `Poolside` from the new-thread menu.

To configure it manually, install the [Poolside Agent CLI](https://github.com/poolsideai/pool), make sure `pool` is on your `PATH`, then add it as a [Custom Agent](#custom-agents):

```json [settings]
{
  "agent_servers": {
    "Poolside": {
      "command": "pool",
      "args": ["acp"],
      "type": "custom"
    }
  }
}
```

See [Poolside's Zed documentation](https://docs.poolside.ai/tools/zed) for more setup details.

## Start an Agent Thread {#start-thread}

Open the [Agent Panel](./agent-panel.md), then use the agent selector or the new-thread menu to start a thread with an installed agent.

You can also create keybindings for specific agents with {#action agent::NewExternalAgentThread}.

## Configuration Boundaries {#configuration-boundaries}

Agents run as separate processes that communicate with Zed over ACP. This creates a boundary between Zed configuration and agent-native configuration.

| Capability                                | Behavior in agent threads                                                         |
| ----------------------------------------- | ------------------------------------------------------------------------------------------ |
| Model/provider config                     | Usually owned by the agent                                                        |
| Auth/API keys/subscriptions               | Usually owned by the agent                                                        |
| Zed Skills                                | Do not apply as Zed Skills                                                                 |
| Native agent skills/instructions          | Depends on the agent                                                                       |
| Zed MCP servers                           | May be forwarded over ACP                                                                  |
| Native MCP config                         | May also be read by the agent                                                              |
| Tool permissions                          | The agent asks Zed for permission; its own permission settings decide when                 |

## Agent-Specific Auth and Config {#agent-auth-config}

When an agent offers model selection, mode, thinking effort, or a Fast Mode toggle, those controls appear in the message composer. Open **Agent Options** for the agent's other settings.

Agents may have their own sign-in flow, API key setup, subscription behavior, environment variables, and config files.

Examples:

- Claude Agent may use Claude Code auth and Claude-native config.
- Codex may use ChatGPT login, Codex API keys, OpenAI API keys, or Codex-native config.
- Pi Coding Agent is an agent harness. Configure provider auth in Pi.

If an agent supports subscription-backed behavior, configure that in the agent unless the agent's Zed integration says otherwise.

## Remote Projects {#remote-projects}

In a remote project (SSH, WSL or a dev container), agents run on the remote machine, in a **Host** that keeps their threads running while Zed is away. Zed **Attaches** to the Host when you open the project and only Detaches when you close the panel, the window or the project, or quit. Threads keep running, prompts wait for the next window that Attaches, and a second machine sees and drives the same threads. See [Agent Threads on the Remote](../remote-development.md#agent-threads-on-the-remote).

The agent's command, environment and MCP servers come from the remote machine's server settings, not from your local settings: local `agent_servers` and `context_servers` entries don't apply to remote threads. Set them in the server settings on the remote, as described in [Agent settings on the remote](../remote-development.md#agent-settings-on-the-remote). Agents that only speak ACP v1, such as [Cursor](#cursor), are the exception: Zed starts them directly with your local settings, and their threads stop when Zed goes away.

Agents read credentials on the remote, or through their own sign-in flow, which you can complete from any Zed window Attached to the Host.

## Custom Agents {#custom-agents}

Use custom agents when you are developing an ACP-compatible agent or need to run an agent that is not in the registry.

Open [Agent Settings](./agent-settings.md), go to the **Agents** page, click `Add Agent`, and choose `Add Custom Agent`. Zed opens your settings file with an `agent_servers` entry.

```json [settings]
{
  "agent_servers": {
    "my-agent": {
      "type": "custom",
      "command": "node",
      "args": ["~/projects/agent/index.js", "--acp"],
      "env": {}
    }
  }
}
```

Registry-installed agents can also have per-agent settings under `agent_servers.<agent-id>`.

## Extension-Provided Agents {#extension-agents}

Extension-provided agents are deprecated. The [ACP Registry](#registry) is now the way to install agents.

For details, see [Agent Server Extensions](../extensions/agent-servers.md).

## Importing Threads {#importing-threads}

Zed can import existing threads from configured agents so they appear in your [Thread History](./agent-panel.md#multiple-threads) alongside the rest of your threads.

Open the Threads Sidebar with {#kb multi_workspace::ToggleWorkspaceSidebar}, then open Thread History by clicking the clock icon at the bottom of the sidebar or running {#action agents_sidebar::ToggleThreadHistory} from the Command Palette. Click **Import Threads**, choose the agents you want to import from, then click **Import Threads** again.

Zed connects to each selected agent over ACP and adds sessions that are not already in your history. Imported threads are archived entries; open one to restore it and continue where you left off.

Only configured agents appear in the import dialog. Sessions without an associated working directory are skipped, and re-importing is safe because threads already in your history are skipped.

In a remote project, the sidebar lists the threads the remote's Host runs. Threads from before the Host are in the agent's own session history on the remote: import them this way, and opening one continues it on the Host.

## MCP {#mcp}

Zed-configured [MCP servers](./mcp.md) may be forwarded to agents over ACP. Agents may also read their own native MCP configuration. In a remote project, threads get the MCP servers from the remote's server settings instead of your local ones. See [Remote Projects](#remote-projects).

If an MCP tool does not appear in an agent, check both Zed's MCP server configuration and the agent's native MCP configuration.

## Debugging {#debugging-agents}

Use {#action dev::OpenAcpLogs} from the Command Palette to inspect messages between Zed and an agent.

Include ACP logs when reporting issues with agents.
