---
title: Paired Devices API
description: The contract between Zed, acting as a Host, and the mobile app - the QR payload, the Pairing request and the ACP connection.
---

# Paired Devices API

This is the contract the mobile app is built against. Zed is the **Host**, and the phone becomes a **Paired Device** through **Pairing** (see `GLOSSARY.md`). The phone talks to the Host over the user's tailnet only: plain HTTP for Pairing, then a WebSocket that carries [ACP](https://agentclientprotocol.com) with the Host acting as the agent. The decisions behind it are in `docs/adr/0002-paired-devices-speak-acp.md` and `docs/adr/0003-host-reachable-only-over-the-tailnet.md`.

The code lives in the `paired_devices` crate.

## QR payload

The Pair a Device dialog shows a QR code that holds one JSON object:

```json
{
  "version": 1,
  "host_name": "studio",
  "tailnet_ipv4": "100.101.102.103",
  "magic_dns_name": "studio.tail1234.ts.net",
  "port": 43210,
  "pairing_code": "3q2-7wEXAMPLEcodeAAAAA",
  "tailscale_auth_key": "tskey-auth-kEXAMPLECNTRL-EXAMPLEsecret"
}
```

| Field                | Type             | Meaning                                                                                    |
| -------------------- | ---------------- | ------------------------------------------------------------------------------------------ |
| `version`            | number           | Payload version. Refuse versions you don't know. This page describes version 1.            |
| `host_name`          | string           | The computer's name on the tailnet. Show it to the user.                                   |
| `tailnet_ipv4`       | string           | The Host's Tailscale IPv4 address. Connect to this.                                        |
| `magic_dns_name`     | string or `null` | The Host's MagicDNS name, without a trailing dot. `null` when the tailnet has no MagicDNS. |
| `port`               | number           | The port the Host listens on.                                                              |
| `pairing_code`       | string           | A one-time code for the Pairing request.                                                   |
| `tailscale_auth_key` | string           | A Tailscale auth key that adds the phone to the Host's tailnet.                            |

A pairing code works once, for 10 minutes, and only while the dialog that shows it is open.

### Joining the tailnet

The phone joins the Host's tailnet itself, with TailscaleKit embedded in the app, so it doesn't need the Tailscale app (`docs/adr/0003-host-reachable-only-over-the-tailnet.md`). Join with `tailscale_auth_key` before sending the Pairing request, and send the request through the tailnet: the Host looks up which Tailscale device the request came from and records it, so that Revoke can remove the phone from the tailnet.

The key:

- works once,
- is approved in advance, so the phone joins without an admin's approval,
- tags the phone `tag:zed-paired-device`, which the user's tailnet policy lets reach only the Host's port,
- isn't ephemeral, so the phone stays on the tailnet while it's offline,
- expires after 10 minutes, like the pairing code. If Tailscale refuses that expiry, it expires after a day instead.

The Host deletes the key when the Pair a Device dialog closes, whether or not it was used. A phone that already joined stays on the tailnet. Keep the phone's Tailscale state for later connections; don't join again with the key.

On iOS 17 and later, iOS blocks plain connections to bare IP addresses such as `tailnet_ipv4`. Opt out with `NSAllowsLocalNetworking`, or connect through TailscaleKit's own dialer.

## Pairing request

Exchange the pairing code for a device token:

```http
POST http://100.101.102.103:43210/v1/pair
Content-Type: application/json

{"pairing_code":"3q2-7wEXAMPLEcodeAAAAA","device_name":"Pixel 9","push_token":null}
```

| Field          | Type             | Meaning                                                                                           |
| -------------- | ---------------- | ------------------------------------------------------------------------------------------------- |
| `pairing_code` | string           | From the QR payload.                                                                              |
| `device_name`  | string           | Shown in Zed's list of Paired Devices. 1 to 64 characters.                                        |
| `push_token`   | string, optional | Stored for push notifications, which the Host doesn't send yet. Up to 4096 bytes. Omit or `null`. |

The request needs a `Content-Length` header, and the body can be up to 16 KiB. On success, the Host answers `200 OK`:

```json
{
  "device_id": "0b6f5a3e-2f1d-4c84-9f61-3d0c7c1b9a55",
  "device_token": "kq1n4Z3sEXAMPLEtokenEXAMPLEtokenEXAMPLEtok"
}
```

Store the device token in the phone's secure storage. The Host keeps only its hash, so it can't show it again; if it's lost, pair again.

### Errors

Errors have a JSON body:

```json
{
  "error": {
    "code": "invalid_pairing_code",
    "message": "This pairing code is invalid or has expired. Show a new code in Zed and scan it again."
  }
}
```

| Status | `code`                 | When                                                                          |
| ------ | ---------------------- | ----------------------------------------------------------------------------- |
| 400    | `invalid_request`      | The body isn't valid JSON, or a field is empty or too long.                   |
| 403    | `invalid_pairing_code` | The code is unknown, was already used, has expired, or its dialog was closed. |
| 411    | `length_required`      | There's no `Content-Length` header.                                           |
| 413    | `request_too_large`    | The body is larger than 16 KiB.                                               |
| 500    | `internal_error`       | The Host couldn't save the device.                                            |

`message` is written for the user and can be shown as is.

## Device connection

Open a WebSocket with the device token in the `Authorization` header. Never put the token in the URL.

```http
GET ws://100.101.102.103:43210/v1/acp
Authorization: Bearer kq1n4Z3sEXAMPLEtokenEXAMPLEtokenEXAMPLEtok
```

- Without a token, or with an unknown or revoked one, the Host answers `401 Unauthorized` with an `unauthorized` error body instead of upgrading.
- Each Paired Device has one connection. A new connection from the same device closes the previous one, which a phone that slept may have left half-open.
- Revoking the device in Zed closes its connection at once. Its next connection gets `401`.

### ACP over the WebSocket

Each text frame carries one JSON-RPC message. Binary frames close the connection.

The Host speaks ACP protocol version 1 as an agent. Send `initialize` first. Paired Devices run no tools, so the Host ignores their file system and terminal capabilities.

In the `initialize` response, `agentInfo` introduces the Host: `name` is `zed`, `title` is the Host's name on the tailnet, and `version` is Zed's version. It lists no `authMethods`, because the device token already authenticated the connection. `agentCapabilities` advertises `loadSession` and the `list` and `close` session capabilities.

## Threads as sessions

Each Thread on the Host is an ACP session. Its session ID is the Thread's ID in Zed, a UUID, not the agent's own session ID: agents' session IDs are unique only per agent. Session IDs stay the same across connections and Host restarts.

### Listing Threads

`session/list` returns every Thread the Host knows that isn't archived, in every Project, whether or not the Project has a window open. Drafts, which have no messages yet, are left out. The most recently updated Thread comes first. All Threads come in one page, so there's no `nextCursor`. With `cwd`, only the Threads whose Project includes that folder are returned.

Each `SessionInfo` has the Thread's first Project folder as `cwd`, the others as `additionalDirectories`, its `title` and `updatedAt`, and Zed's details under `_meta.zed`:

```json
{
  "sessionId": "5f0c7a52-0d6e-4b0e-9a7c-3a7a2b1f9c10",
  "cwd": "/Users/me/code/app",
  "title": "Fix the login form",
  "updatedAt": "2026-12-03T10:24:51+00:00",
  "_meta": {
    "zed": {
      "agent": "claude-code",
      "status": "running",
      "project": {
        "paths": ["/Users/me/code/app"],
        "remote": null
      }
    }
  }
}
```

| Field            | Type             | Meaning                                                                                                                                               |
| ---------------- | ---------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------- |
| `agent`          | string           | The ID of the agent running the Thread. `Zed Agent` is Zed's own agent.                                                                               |
| `status`         | string           | `running`, `waiting_for_permission`, `idle` or `failed`. A Thread that isn't loaded on the Host is `idle`.                                            |
| `project.paths`  | array of strings | The Project's folders. For a remote Project, these are paths on the remote computer.                                                                  |
| `project.remote` | object or `null` | `null` for a Project on the Host. Otherwise `kind` is `ssh`, `wsl` or `docker`, and `name` is the remote computer's name as Zed shows it to the user. |

### Thread status

The Host sends `_zed/thread_status` whenever a Thread's status changes, for every Thread the device can list, whether or not the device loaded it:

```json
{
  "jsonrpc": "2.0",
  "method": "_zed/thread_status",
  "params": {
    "sessionId": "5f0c7a52-0d6e-4b0e-9a7c-3a7a2b1f9c10",
    "status": "waiting_for_permission"
  }
}
```

`status` takes the same values as in the listing. A Thread becomes `idle` when it's no longer loaded on the Host.

### Loading a Thread

`session/load` loads a saved Thread on the Host and replays its history as `session/update` notifications before it answers. If the Thread's Project has no window, the Host opens it without one. The Host ignores `cwd`, `additionalDirectories` and `mcpServers`: a Thread always runs in its own Project, with the MCP servers Zed configures.

From then on, the Host sends the Thread's updates as they happen, until the device closes the session or disconnects:

- `user_message_chunk`, `agent_message_chunk` and `agent_thought_chunk`. Text streams in pieces: append each chunk to the previous one of the same kind.
- `tool_call` and `tool_call_update`. Updates carry only the fields that changed. A tool call that edited a file carries a `diff` content item with the file's `path`, `oldText` (absent for a new file) and `newText`. Terminal output isn't sent yet.
- `session_info_update` with the Thread's `title`, after the history and whenever the title changes.

Several devices can load the same Thread; each receives its updates. Loading a session the device already has open replays its history again.

The Thread stays loaded while any device has it open. Close it with `session/close` when the user leaves it. A Project that has no window is closed once none of its Threads is open on a device or running.

### Changed files

`_zed/changed_files` returns the files a Thread has changed that nobody has kept or rejected in Zed yet:

```json
{
  "jsonrpc": "2.0",
  "id": 7,
  "method": "_zed/changed_files",
  "params": { "sessionId": "5f0c7a52-0d6e-4b0e-9a7c-3a7a2b1f9c10" }
}
```

```json
{
  "jsonrpc": "2.0",
  "id": 7,
  "result": {
    "files": [
      {
        "path": "/Users/me/code/app/src/login.ts",
        "linesAdded": 12,
        "linesRemoved": 3
      }
    ]
  }
}
```

Zed tracks a Thread's changes only while the Thread is loaded, so a Thread that isn't loaded returns no files.

### Errors

| Code     | When                                                                                                                                                                                                   |
| -------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `-32002` | There's no Thread with this session ID, or it's a draft.                                                                                                                                               |
| `-32050` | The Thread's Project is on a remote computer that Zed isn't connected to, and reconnecting needs a password or passphrase. `message` asks the user to connect from the computer; `data.host` names it. |
| `-32603` | Anything else, such as an agent that can't load saved Threads. `message` is written for the user.                                                                                                      |

## Versioning

- A QR payload with a new `version` may change any field. The app should ask the user to update when it sees a version it doesn't know.
- The HTTP paths carry their version (`/v1/...`). The Host adds a new path rather than changing these.
- ACP negotiates its own protocol version in `initialize`.
