# Paired Devices speak ACP over a WebSocket

Toward a **Paired Device**, the **Host** acts as an ACP agent. Each Paired Device has one WebSocket that carries all of its **Threads** as ACP sessions. We chose ACP because Zed's thread model is already built from ACP session updates (`AcpThread::handle_session_update`), so the Host mostly re-sends what it already has. It also gives the mobile app a documented protocol with existing client libraries. What ACP lacks gets Zed-specific extension methods:

- listing `Project`s and agents,
- a Thread's running or waiting status,
- the Thread's shared message queue,
- withdrawing a permission request that another screen already answered.

## Considered Options

- **A custom JSON protocol shaped exactly to the phone.** Rejected because we'd have to design, document and maintain it ourselves.
- **Zed's own protobuf protocol (`proto`, used by `remote_server`).** Rejected because it has no Thread messages, and it would tie the phone to Zed's internal protocol, which changes with every release.
