# AI only through external ACP agents

The owner uses AI only through external agents from the ACP registry, Claude Agent and Cursor, so the fork has no built-in AI: no built-in LLM providers, no Zed Agent, no inline assistant in the editor or the terminal, and no AI commit messages. Edit predictions use GitHub Copilot only, so Copilot keeps its sign-in while Copilot Chat goes. The built-in AI is a large part of the agent crates, which upstream changes more than any others, and the owner's database holds no Zed Agent **Threads**, so it cost build time and pick conflicts for features nobody runs. What the owner uses stays: external agents, MCP servers, **Paired Devices**, the Claude usage indicator, the threads sidebar, and the Skills page with the skill creator.

## Consequences

- New Threads start with the agent used last, then the first agent in `agent_servers`, then the agent registry. The same chain applies wherever no agent is named: restoring a saved agent panel whose agent no longer exists, opening a shared Thread, and a Paired Device starting a Thread without an agent ID. The Paired Devices API stays compatible ([ADR 0002](./0002-paired-devices-speak-acp.md)).
- Features that only Zed Agent used go with it: profiles, tool permissions, terminal sandboxing, title regeneration and "new Thread from summary".
- The model crates keep only what external Threads use: image encoding for attachments, the disabled-reason type, and the model picker's UI components.
- Every agent is external, so the UI and docs call them "Agents", not "External Agents". Code identifiers, action names, settings keys and file names keep "external" so upstream picks apply cleanly ([ADR 0005](./0005-upstream-changes-arrive-by-cherry-pick.md)).
