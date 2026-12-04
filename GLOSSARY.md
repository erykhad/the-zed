# the-zed

Domain terms for this fork of Zed that the code-level glossary (`docs/src/development/glossary.md`) doesn't define. For everything else, such as `Project`, `Workspace` and `Worktree`, use that glossary's names.

## Language

### Agents

**Thread**:
One conversation with one agent, working in one `Project`.
_Avoid_: Session, chat, conversation

### Paired Devices

**Host**:
The computer whose agents run the **Threads** that **Paired Devices** control.
_Avoid_: Daemon, server, desktop

**Paired Device**:
A phone or other device that has completed **Pairing** with a **Host**, and can control that Host's **Threads**.
_Avoid_: Client, remote, mobile

**Pairing**:
The one-time exchange, started from a QR code the **Host** shows, that turns a device into a **Paired Device**.
_Avoid_: Linking, login
