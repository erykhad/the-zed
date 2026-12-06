# AI Privacy

This page explains the privacy and trust boundaries for AI features in Zed,
including [External Agents](./external-agents.md) and [Edit Prediction](./edit-prediction.md).

Zed does not retain your prompts or code context. External Agents and Terminal
Threads send them to their own providers, and GitHub Copilot handles edit
predictions, each under its own terms. Some providers retain data for specific models; see
[provider safety retention](#provider-safety-retention-for-designated-models).

## AI Request Paths

| Path                                                         | Who handles model requests                        | What to know                                                                                                                                        | Details                                                                                           |
| ------------------------------------------------------------ | ------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------- |
| [External Agents](./external-agents.md)                      | The External Agent and its configured providers   | The External Agent handles model requests under its own terms. Tool and MCP behavior depends on agent and ACP configuration.                        | [External Agents](./external-agents.md)                                                           |
| [Terminal Threads](./terminal-threads.md)                    | The CLI or TUI running in the terminal            | The CLI or TUI owns its auth, model routing, tools, instructions, MCP configuration, and data handling.                                             | [Terminal Threads](./terminal-threads.md)                                                         |
| [Edit Prediction](./edit-prediction.md)                      | The selected edit prediction provider             | Each keystroke can send local editing context to the selected provider. The provider follows its own terms.                                         | [Edit Prediction](./edit-prediction.md)                                                           |
| [MCP](./mcp.md) and integrations                             | Configured MCP servers and external systems       | MCP tools can read, edit, search, run commands, fetch URLs, or call external systems, depending on the server and the agent's permission prompts.    | [MCP](./mcp.md)                                                                                   |
| Project trust and skills                                     | Zed and the trusted worktree                      | Zed lists project-local skills only from trusted worktrees. External Agents and Terminal Threads read their own instruction files.                  | [Worktree Trust](../worktree-trust.md), [Skills](./skills.md)                                     |

## Provider Safety Retention for Designated Models

Some providers require limited data retention for specific models as a condition
of offering them, on every platform where those models are available. Anthropic
retains prompts and outputs for models it designates as Covered Models, including
Claude Fable 5.2, Claude Fable 5.1, and Claude Fable 5, for at least 30 days for trust and safety
purposes. This retention applies wherever these models are served. See
[Anthropic's data retention practices for Covered Models](https://support.claude.com/en/articles/15425996-data-retention-practices-for-covered-models).

For these models:

- The no-training commitment still applies. Retained data is used for safety
  review, not model training.
- Zed does not retain your prompts or outputs. Retention happens at the
  provider, under the provider's documented access controls and deletion
  timelines.

If you don't want provider-side retention, use a model that the provider has
not designated for safety retention. Using your own API key or subscription
does not avoid this retention for covered models, because providers apply it on
every platform where those models are offered.

## AI Data Retained by Zed

Zed does not send AI feedback, Threads, or edit prediction training data
anywhere.

## Controls and Related Privacy Docs

- [Telemetry](../telemetry.md): Zed does not collect or upload telemetry. The
  page lists every request Zed itself makes, including Claude usage checks and
  the ACP registry.
- [AI Quick Start](./quick-start.md#turn-ai-off): How to turn AI off.
