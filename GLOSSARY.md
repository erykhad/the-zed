# the-zed

Domain terms for this fork of Zed that the code-level glossary (`docs/src/development/glossary.md`) doesn't define. For everything else, such as `Project`, `Workspace` and `Worktree`, use that glossary's names.

## Language

### Agents

**Thread**:
One conversation with one agent, working in one `Project`.
_Avoid_: Session, chat, conversation

### GitHub

**Thread Branch**:
The branch a **Thread** works on in one of its repositories: the one checked out there when the Thread was created, replaced only when the Thread sends a message while a different branch is checked out. A Thread has one per repository.
_Avoid_: Current branch, checked-out branch

**Linked Pull Request**:
The GitHub pull request a **Thread** belongs to in one of its repositories, linked by hand, by creating it from Zed, or by discovery from that repository's **Thread Branch**. A link set by hand always wins over the others. A Thread has at most one per repository.
_Avoid_: Thread PR, associated PR

**Review Conversation**:
A discussion on a pull request anchored to a file or line, which can be resolved. Never shortened to "thread" or "conversation", which mean a **Thread**.
_Avoid_: Review thread, conversation, thread

**PR Comment**:
A general comment on a pull request, not anchored to code, which can't be resolved.
_Avoid_: Issue comment, timeline comment

**Watch**:
The opt-in state of a pull request in which exactly one **Thread** is woken automatically by new **Review Conversations** or newly failed checks on it.
_Avoid_: Babysitter, auto-fix, subscription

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
