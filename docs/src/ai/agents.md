---
title: AI Agents in Zed
description: Compare Zed Agent, External Agents, and Terminal Threads.
---

# Agents

Zed supports three agent paths. Choose the path based on how you want agentic work to run.

| Agent path                                | Runs in                                             | Uses                                                                                       | Best when                                                                              |
| ----------------------------------------- | --------------------------------------------------- | ------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------- |
| [Zed Agent](./zed-agent.md)               | [Agent Panel](./agent-panel.md) and Threads Sidebar | Native tools, skills, [instructions](./instructions.md), MCP                               | You want Zed's native agent integration                                                |
| [External Agents](./external-agents.md)   | Agent Panel and Threads Sidebar                     | ACP agent process and its own auth/config                                                  | You want Claude, Codex, OpenCode, Copilot, Cursor, Pi, or another ACP-integrated agent |
| [Terminal Threads](./terminal-threads.md) | Threads Sidebar and terminal                        | Native CLI/TUI auth/config                                                                 | You want the tool's command-line experience organized in Zed                           |

An agent path is sometimes called a harness. It is the way agentic work is started, displayed, configured, and controlled in Zed.

## Thread Types {#thread-types}

Threads are the units shown in the [Threads Sidebar](./parallel-agents.md#threads-sidebar). Thread types include:

- [Zed Agent](./zed-agent.md) threads
- [External Agent](./external-agents.md) threads
- [Terminal Threads](./terminal-threads.md)

Use [Parallel Agents](./parallel-agents.md) to run and manage multiple threads at once.
