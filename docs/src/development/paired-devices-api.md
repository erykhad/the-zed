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
- tags the phone `tag:zed-paired-device`, which the user's tailnet policy lets reach only the Host's port once its default rule that allows all traffic is removed ([setup](../ai/paired-devices.md)),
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

### Pairing errors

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
        "id": "3f9a1c0e5b7d2e4f6a8b0c1d2e3f4a5b",
        "paths": ["/Users/me/code/app"],
        "remote": null
      }
    }
  }
}
```

| Field                 | Type             | Meaning                                                                                                                                                                                               |
| --------------------- | ---------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `agent`               | string           | The ID of the agent running the Thread.                                                                                                                                                               |
| `status`              | string           | `running`, `waiting_for_permission`, `idle` or `failed`. A Thread that isn't loaded on the Host is `idle`.                                                                                            |
| `project.id`          | string           | The Project's ID, the same as in `_zed/projects`. Use it to start a Thread in the same Project.                                                                                                       |
| `project.paths`       | array of strings | The Project's folders. For a remote Project, these are paths on the remote computer.                                                                                                                  |
| `project.remote`      | object or `null` | `null` for a Project on the Host. Otherwise `kind` is `ssh`, `wsl` or `docker` (`other` for a kind this page doesn't name yet), and `name` is the remote computer's name as Zed shows it to the user. |
| `project.unavailable` | object, optional | Present when the Project is on a remote computer Zed can't reach now. See [Unavailable remote Projects](#unavailable-remote-projects).                                                                |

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
- `tool_call` and `tool_call_update`. Updates carry only the fields that changed. A tool call that edited a file carries a `diff` content item with the file's `path`, `oldText` (absent for a new file) and `newText`. When the agent reported its edit as a patch, there's one `diff` item per hunk, holding only the lines the hunk changes, and a patch Zed can't read arrives as text. Terminal output isn't sent yet.
- `plan`, with the agent's whole plan, after the history and whenever it changes. An empty plan clears it. Plans an agent keeps as a Markdown file aren't sent.
- `session_info_update` with the Thread's `title`, after the history and whenever the title changes.

Several devices can load the same Thread; each receives its updates. Loading a session the device already has open replays its history again. The response carries the Thread's `configOptions`; see [Model and mode](#model-and-mode).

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

## Starting Threads

### Known Projects

`_zed/projects` lists every Project a device can start a Thread in. Send it with empty params, `{}`.

```json
{
  "jsonrpc": "2.0",
  "id": 3,
  "result": {
    "projects": [
      {
        "id": "3f9a1c0e5b7d2e4f6a8b0c1d2e3f4a5b",
        "name": "app",
        "paths": ["/Users/me/code/app"],
        "remote": null
      },
      {
        "id": "a07c5e2b9d1f4c3e8b6a5d4c3b2a1f0e",
        "name": "api",
        "paths": ["/home/me/api"],
        "remote": { "kind": "ssh", "name": "build-box" }
      }
    ]
  }
}
```

The list has the Projects of Zed's Open Recent, local and remote, newest first and grouped the same way: the git worktrees of one repository show as one Project, named after the repository, with the folders that were open last. After them come the Projects of the Threads `session/list` returns that Open Recent doesn't have. `paths` and `remote` mean the same as in `session/list`.

A Project's `id` is derived from its folders and its remote computer, so it stays the same while the Project does, across Zed versions. Treat it as opaque.

### Unavailable remote Projects

A Project on a remote computer that Zed can't reach now has an `unavailable` object, in `_zed/projects` and in the `project` of listed sessions:

```json
{
  "reason": "needs_authentication",
  "message": "Zed can't reach build-box without a password or passphrase. Connect from the computer, then try again."
}
```

| `reason`               | When                                                                                                  |
| ---------------------- | ----------------------------------------------------------------------------------------------------- |
| `needs_authentication` | The last time Zed connected without a window, the remote computer asked for a password or passphrase. |
| `disconnected`         | A window on the computer lost its connection to the remote computer and stopped reconnecting.         |
| `reconnecting`         | A window on the computer is reconnecting to the remote computer.                                      |

`message` is written for the user. Loading or starting a Thread in such a Project fails with `-32050` and the same `reason`, except that the Host tries connecting again for `needs_authentication`, in case the user fixed it.

### Agents

`_zed/agents` lists the agents a device can start a Thread with. Send it with empty params, `{}`.

```json
{
  "jsonrpc": "2.0",
  "id": 4,
  "result": {
    "agents": [
      { "id": "claude-acp", "name": "Claude Agent" },
      { "id": "cursor", "name": "Cursor" }
    ]
  }
}
```

The list holds the agents configured in Zed's settings, by name. The list is the Host's configuration; a remote Project uses the agents configured on its remote computer, so an agent can be missing there.

### Creating a session

`session/new` starts a Thread. Choose the Project and the agent under `_meta.zed`:

```json
{
  "jsonrpc": "2.0",
  "id": 5,
  "method": "session/new",
  "params": {
    "cwd": "/Users/me/code/app",
    "mcpServers": [],
    "_meta": {
      "zed": {
        "projectId": "3f9a1c0e5b7d2e4f6a8b0c1d2e3f4a5b",
        "agent": "claude-acp"
      }
    }
  }
}
```

| Field       | Type             | Meaning                                                                                                                           |
| ----------- | ---------------- | --------------------------------------------------------------------------------------------------------------------------------- |
| `projectId` | string, optional | From `_zed/projects`. Without it, the Host looks for a local Project whose folders are exactly `cwd` and `additionalDirectories`. |
| `agent`     | string, optional | From `_zed/agents`. Without it, the Host uses the agent a new Thread in Zed's agent panel would use.                              |

The Host ignores `mcpServers`: a Thread uses the MCP servers Zed configures. The response has the new Thread's `sessionId` and its `configOptions`, and the device has the session open, as after `session/load`. Send the first message with `session/prompt`.

- Without `agent`, the Thread uses the agent used last in Zed's agent panel, then the first agent in Zed's `agent_servers` settings, by ID. Without either, `session/new` fails with `-32602`; name an agent from `_zed/agents` instead.
- If no window shows the Project, the Host opens it without a window, and no window appears on the computer. Opening the Project in Zed later shows the Thread in its agent panel while the Thread is running or a device has it open.
- The new Thread appears in other devices' `session/list` and in Zed's threads sidebar once it has its first message. Until then it's a draft.
- A remote Project that Zed can't reach fails with `-32050`, as for `session/load`.

### Model and mode

A Thread's model and mode are ACP session configuration options. `session/new` and `session/load` return them as `configOptions`; change one with `session/set_config_option`, which needs the session open on the device and returns all the options again.

```json
{
  "jsonrpc": "2.0",
  "id": 6,
  "method": "session/set_config_option",
  "params": {
    "sessionId": "5f0c7a52-0d6e-4b0e-9a7c-3a7a2b1f9c10",
    "configId": "model",
    "value": "smart"
  }
}
```

- When the agent reports configuration options of its own, those are the options, as the agent describes them.
- Otherwise the Host offers a `mode` option (category `mode`) when the agent has modes, with the same choices as Zed's agent panel. Such an agent has no other options: setting any other `configId`, such as `model`, fails with `-32602`.

## Steering a Thread

Load a Thread with `session/load` before you prompt or stop it; the Host sends a device permission requests only for Threads it has loaded. `session/prompt` for a session the device hasn't loaded fails with `-32002`, and `session/cancel` for one is ignored.

### Sending messages

`session/prompt` sends the user's message to the Thread:

- **When the Thread is idle**, the message starts a turn. The Host answers when the turn ends, with its `stopReason`. If the agent stops because of an error, the Host answers with an error instead.
- **When the Thread is running**, the message waits in the Thread's queue, like a message typed in Zed's agent panel while the Thread runs. The Host answers at once with `stopReason` `end_turn` and the queued message's ID under `_meta.zed`. The Thread sends queued messages in order, one per turn, when the current turn ends.

```json
{
  "stopReason": "end_turn",
  "_meta": { "zed": { "queuedMessageId": 3 } }
}
```

The message then appears in the Thread's updates as `user_message_chunk`s, as it does on every other screen showing the Thread, so don't add it to the transcript yourself.

A message that starts with one of the agent's built-in commands runs the bare command, which doesn't show as a message. The rest of the message, if any, goes to the front of the queue and is sent when the command's turn ends, as in the agent panel.

### The queue

The Host sends `_zed/message_queue` with the Thread's whole queue after `session/load` and whenever the queue changes, whoever changed it: a Paired Device, the agent panel, or the Thread sending the next message.

```json
{
  "jsonrpc": "2.0",
  "method": "_zed/message_queue",
  "params": {
    "sessionId": "5f0c7a52-0d6e-4b0e-9a7c-3a7a2b1f9c10",
    "messages": [
      {
        "id": 3,
        "content": [{ "type": "text", "text": "Then add tests" }]
      }
    ],
    "paused": false
  }
}
```

| Field      | Type    | Meaning                                                                                                                                      |
| ---------- | ------- | -------------------------------------------------------------------------------------------------------------------------------------------- |
| `messages` | array   | The queued messages, next first. `id` is unique within the Thread's queue and matches `queuedMessageId`. `content` holds ACP content blocks. |
| `paused`   | boolean | `true` when the queue waits for the user instead of sending when the turn ends, for example after the Thread was stopped.                    |

The device can't change the queue yet; edit or remove queued messages in Zed.

### Stopping

`session/cancel` stops the Thread's current turn, like the agent panel's Stop button. The prompt that started the turn is answered with `stopReason` `cancelled`, open permission requests are withdrawn, and the queue pauses until the user sends another message from any screen.

### Permission requests

When the agent asks for permission, the Host sends `session/request_permission` to every device that has the Thread loaded, while Zed's agent panel shows the same prompt. A device that loads the Thread while a request is open receives it then.

```json
{
  "jsonrpc": "2.0",
  "id": 12,
  "method": "session/request_permission",
  "params": {
    "sessionId": "5f0c7a52-0d6e-4b0e-9a7c-3a7a2b1f9c10",
    "toolCall": { "toolCallId": "toolu_01", "title": "Run cargo test" },
    "options": [
      { "optionId": "allow", "name": "Allow once", "kind": "allow_once" },
      {
        "optionId": "always_allow:terminal",
        "name": "Always for terminal",
        "kind": "allow_always"
      },
      { "optionId": "deny", "name": "Deny", "kind": "reject_once" }
    ],
    "_meta": {
      "zed": { "requestId": "9c1e9d0a-5b6f-4d1e-8a43-2f7b8c6d5e4f" }
    }
  }
}
```

- `toolCall` refers to a tool call already sent in the Thread's updates, unless a subagent of the Thread asked. A subagent's requests come in its parent Thread's session, so that the parent doesn't stall, with `_meta.zed.subagent.title` naming the subagent's Thread; its tool calls aren't in the parent's updates. A request that isn't about a tool call gets a `toolCallId` of `permission-` followed by its `requestId`, and its `title`. `_meta.zed.description` then explains the request when the agent gave a reason.
- `options` are what the user can choose: usually allow once, always allow and deny. Show each option's `name`.
- Answer with `{"outcome": {"outcome": "selected", "optionId": "..."}}`. "Always allow" from a device has the same effect as in Zed. Answering `cancelled` only dismisses the prompt on this device; it stays open on the other screens.

The first answer from any screen wins. The Host then sends every other device that was asked `_zed/permission_withdrawn`, and cancels its request with `$/cancel_request`. The Host also withdraws a request when the agent no longer needs an answer, for example after `session/cancel`. Any answer to a withdrawn request is ignored.

```json
{
  "jsonrpc": "2.0",
  "method": "_zed/permission_withdrawn",
  "params": {
    "sessionId": "5f0c7a52-0d6e-4b0e-9a7c-3a7a2b1f9c10",
    "toolCallId": "toolu_01",
    "requestId": "9c1e9d0a-5b6f-4d1e-8a43-2f7b8c6d5e4f"
  }
}
```

## Pull requests

The Host shows a device the GitHub pull requests of its Threads, as the Thread's badge and the pull request tab show them in Zed ([GitHub Pull Requests](../github-pull-requests.md)). The Host makes every GitHub request with the token found on the computer; the device never talks to GitHub. A Thread offers only its own Linked Pull Requests: a request about any other pull request fails with `-32002`.

### Listing pull requests

`_zed/pull_requests` returns the pull requests of every Thread `session/list` returns that has any, in the same order. Send it with empty params, `{}`.

```json
{
  "jsonrpc": "2.0",
  "id": 8,
  "result": {
    "threads": [
      {
        "sessionId": "5f0c7a52-0d6e-4b0e-9a7c-3a7a2b1f9c10",
        "pullRequests": [
          {
            "host": "github.com",
            "owner": "octo",
            "name": "app",
            "number": 12,
            "title": "Fix the login form",
            "url": "https://github.com/octo/app/pull/12",
            "state": "open",
            "checks": "failing",
            "unresolvedReviewConversations": 2,
            "watching": false,
            "wakesOnFailedChecks": false,
            "folder": "/Users/me/code/app"
          }
        ]
      }
    ]
  }
}
```

| Field                           | Type             | Meaning                                                                                                    |
| ------------------------------- | ---------------- | ---------------------------------------------------------------------------------------------------------- |
| `host`, `owner`, `name`         | string           | The GitHub host and repository the pull request is in. With `number`, they name it in the requests below.  |
| `number`                        | number           | The pull request's number.                                                                                 |
| `title`, `url`                  | string           | As on GitHub.                                                                                              |
| `state`                         | string           | `draft`, `open`, `merged` or `closed`.                                                                     |
| `checks`                        | string or `null` | The rollup of the head commit's checks: `pending`, `passing` or `failing`. `null` when it has no checks.   |
| `unresolvedReviewConversations` | number           | How many Review Conversations are unresolved, outdated ones included, as on GitHub.                        |
| `watching`                      | boolean          | Whether this Thread watches the pull request for new Review Conversations. `false` once the Watch stopped. |
| `wakesOnFailedChecks`           | boolean          | Whether this Thread's Watch also wakes the agent when checks fail. `false` while `watching` is `false`.    |
| `folder`                        | string           | The Thread's folder the pull request belongs to. A Thread has at most one pull request per folder.         |

A Thread's pull requests come in its folders' order. Zed keeps them fresh as described in [Freshness](../github-pull-requests.md#freshness); a connected device counts as Zed being in use, so the timers don't pause.

### Pull request changes

The Host sends `_zed/thread_pull_requests` with a Thread's whole list whenever any field of it changes, for every Thread the device can list. An empty `pullRequests` means the Thread has none any more. Threads that aren't listed, such as drafts and archived Threads, get no notification.

```json
{
  "jsonrpc": "2.0",
  "method": "_zed/thread_pull_requests",
  "params": {
    "sessionId": "5f0c7a52-0d6e-4b0e-9a7c-3a7a2b1f9c10",
    "pullRequests": [
      {
        "host": "github.com",
        "owner": "octo",
        "name": "app",
        "number": 12,
        "title": "Fix the login form",
        "url": "https://github.com/octo/app/pull/12",
        "state": "open",
        "checks": "passing",
        "unresolvedReviewConversations": 0,
        "watching": false,
        "wakesOnFailedChecks": false,
        "folder": "/Users/me/code/app"
      }
    ]
  }
}
```

### Naming a pull request

The requests below take the Thread's `sessionId` and a `pullRequest` object with `host`, `owner`, `name` and `number`, copied from the Thread's list. The Thread doesn't need to be loaded.

```json
{
  "sessionId": "5f0c7a52-0d6e-4b0e-9a7c-3a7a2b1f9c10",
  "pullRequest": {
    "host": "github.com",
    "owner": "octo",
    "name": "app",
    "number": 12
  }
}
```

### Review Conversations and PR Comments

`_zed/pull_request_discussion` returns what the pull request tab's Review Conversations and PR Comments sections show:

```json
{
  "jsonrpc": "2.0",
  "id": 9,
  "result": {
    "reviewConversations": [
      {
        "id": "PRRT_kwDOexample",
        "path": "src/login.ts",
        "startLine": 10,
        "endLine": 12,
        "onOldSide": false,
        "isResolved": false,
        "isOutdated": false,
        "resolvedBy": null,
        "canReply": true,
        "canResolve": true,
        "canUnresolve": false,
        "diffHunk": "@@ -8,6 +8,9 @@ export function login() {",
        "comments": [
          {
            "id": "PRRC_kwDOexample",
            "author": "alice",
            "body": "Split this up",
            "createdAt": "2026-12-03T10:24:51+00:00",
            "url": "https://github.com/octo/app/pull/12#discussion_r1"
          }
        ]
      }
    ],
    "prComments": [
      {
        "id": "IC_kwDOexample",
        "author": "carol",
        "body": "Please add tests",
        "createdAt": "2026-12-03T11:02:10+00:00",
        "url": "https://github.com/octo/app/pull/12#issuecomment-1"
      }
    ]
  }
}
```

- `reviewConversations` come grouped by file: files with unresolved ones first, then by path. In a file, unresolved ones come before resolved ones, current ones before outdated ones, then by line. `path` is the file's path in the repository.
- `startLine` and `endLine` are 1-based lines in the file as of the pull request's head; for an outdated one, the lines it was left on. Both are `null` when the conversation is on the whole file. `onOldSide` is `true` when it's on removed lines.
- `resolvedBy` is the login of whoever resolved it, while it's resolved. `canReply`, `canResolve` and `canUnresolve` say what the user's token may do.
- `diffHunk` is the diff hunk it was left on, as of its first comment.
- `prComments` are the pull request's own comments, oldest first; review summaries aren't included. Comment `body` is GitHub-flavored Markdown, `author` is `ghost` for a deleted account, and `createdAt` can be `null`.

### Checks

`_zed/pull_request_checks` returns the checks on the pull request's head commit, with the end of each failed GitHub Actions job's log, as the pull request tab's Checks section shows them:

```json
{
  "jsonrpc": "2.0",
  "id": 10,
  "result": {
    "headRefName": "fix-login",
    "headSha": "9f2c1e0",
    "checks": [
      {
        "name": "CI / test (pull_request)",
        "state": "failed",
        "url": "https://github.com/octo/app/actions/runs/1/job/7",
        "log": {
          "kind": "tail",
          "text": "error: expected `;`",
          "truncated": true
        }
      },
      {
        "name": "lint",
        "state": "passed",
        "url": "https://ci.example.com/lint",
        "log": null
      }
    ]
  }
}
```

- `state` is `failed`, `pending`, `neutral`, `skipped` or `passed`. Failed checks come first, then the others in that order, each by name. `url` can be `null`.
- `log` is set only for failed GitHub Actions jobs. `kind` `tail` has the log's last 200 lines, at most 32 KiB, and `truncated` is `true` when earlier lines were left out. `missing` means GitHub has no log for the job, for example after it expired. `unreadable` has a `message` for the user.

### Send to agent

These requests return the message Zed's Send to agent and Fix with Agent buttons would put in the Thread's message box, so that the device can put it in its own message box for the user to read, change and send with `session/prompt`. Nothing is sent or inserted in Zed. Both answer `{ "text": "..." }`.

`_zed/discussion_message` prepares a message about Review Conversations and PR Comments:

```json
{
  "jsonrpc": "2.0",
  "id": 11,
  "method": "_zed/discussion_message",
  "params": {
    "sessionId": "5f0c7a52-0d6e-4b0e-9a7c-3a7a2b1f9c10",
    "pullRequest": {
      "host": "github.com",
      "owner": "octo",
      "name": "app",
      "number": 12
    },
    "reviewConversationIds": ["PRRT_kwDOexample"],
    "prCommentIds": []
  }
}
```

| Field                   | Type                       | Meaning                                                 |
| ----------------------- | -------------------------- | ------------------------------------------------------- |
| `reviewConversationIds` | array of strings, optional | IDs from `_zed/pull_request_discussion`.                |
| `prCommentIds`          | array of strings, optional | IDs of PR Comments from `_zed/pull_request_discussion`. |

With neither, the message is about every unresolved Review Conversation, as the Thread badge's Send Review Conversations to Agent prepares it. With IDs, it's about those, in the order `_zed/pull_request_discussion` lists them, Review Conversations first.

`_zed/fix_checks_message` prepares the Fix with Agent message for the pull request's failed checks. It reads the checks from GitHub again, with their log tails. It takes only `sessionId` and `pullRequest`.

### Acting on pull requests

These requests do what the same buttons in Zed do, with the same checks and the same errors. They take `sessionId` and `pullRequest` as above, plus the fields below. Zed shows the result at once, and the device gets `_zed/thread_pull_requests` when the Thread's list changes; changes made in Zed reach the device the same way.

| Method                              | Fields                                                                     | Does                                                                                                                      |
| ----------------------------------- | -------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------- |
| `_zed/resolve_review_conversation`  | `reviewConversationId` (string), `resolved` (boolean)                      | Resolves the Review Conversation, or unresolves it with `false`, as the pull request tab's Resolve and Unresolve buttons. |
| `_zed/reply_to_review_conversation` | `reviewConversationId` (string), `body` (string, GitHub-flavored Markdown) | Replies as the user, as the pull request tab's Reply. Leading and trailing whitespace is dropped.                         |
| `_zed/set_watch`                    | `watching` (boolean)                                                       | Turns the Thread's Watch on or off, as the Thread badge's Watch PR toggle.                                                |
| `_zed/set_wake_on_failed_checks`    | `wake` (boolean)                                                           | Turns the Watch's option to also wake the agent on failed checks on or off, as Also Wake on Failed Checks.                |
| `_zed/merge_options`                | none                                                                       | Reads how the pull request can be merged now, as the merge dialog does when it opens.                                     |
| `_zed/merge_pull_request`           | `method`, `headSha`, `confirmUnpushedCommits` (boolean, optional)          | Merges, as the merge dialog's Merge button.                                                                               |
| `_zed/enable_auto_merge`            | `method`, `headSha`, `confirmUnpushedCommits` (boolean, optional)          | Turns on auto-merge, so GitHub merges once the required checks pass, as Enable Auto-Merge.                                |
| `_zed/disable_auto_merge`           | none                                                                       | Turns auto-merge off, as Disable Auto-Merge.                                                                              |

All of them answer `{}` on success, except `_zed/set_watch` and `_zed/merge_options`.

`reviewConversationId` is an `id` from `_zed/pull_request_discussion`. `canReply`, `canResolve` and `canUnresolve` there say what GitHub allows; Zed shows only those buttons, and GitHub refuses the rest.

#### The Watch

`_zed/set_watch` with `watching: true` starts watching from what's on the pull request now. If another Thread held the Watch, it moves to this one and the answer has the notice Zed shows in a toast:

```json
{
  "jsonrpc": "2.0",
  "id": 12,
  "result": { "notice": "Watching moved from Fix the login form" }
}
```

`notice` is `null` otherwise. Turning the Watch on also turns the failed-checks option off, as in Zed. With `watching: false`, the Thread's Watch stops, or a stopped one is cleared; a Watch another Thread holds stays on, and the answer is `{ "notice": null }`.

`_zed/set_wake_on_failed_checks` needs a running Watch of the pull request. Turning it on reads the checks now and counts the ones failing already as reported.

#### Merging

Read `_zed/merge_options` first, show the user what it says, and send their choice back:

```json
{
  "jsonrpc": "2.0",
  "id": 13,
  "result": {
    "headSha": "9f2c1e0",
    "allowedMethods": ["squash", "rebase"],
    "defaultMethod": "squash",
    "blocker": null,
    "autoMerge": { "state": "unavailable" },
    "unpushedCommits": {
      "branch": "fix-login",
      "count": 2,
      "label": "2 commits not pushed"
    }
  }
}
```

| Field             | Type             | Meaning                                                                                                                                                                                                                                     |
| ----------------- | ---------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `headSha`         | string           | The head commit Zed shows. Send it back as `headSha`: GitHub refuses the merge if commits were pushed since.                                                                                                                                |
| `allowedMethods`  | array of strings | The methods the repository allows, in GitHub's order: `merge` (a merge commit), `squash` and `rebase`. Empty when the repository allows none.                                                                                               |
| `defaultMethod`   | string or `null` | The method last used in Zed for this repository while it's still allowed, else the first allowed one.                                                                                                                                       |
| `blocker`         | object or `null` | Why merging isn't possible now: `reason` (`merged`, `closed`, `draft`, `conflicts`, `behind`, `pending_checks`, `failing_checks`, `changes_requested`, `review_required` or `rules`) and `description`, written for the user.               |
| `autoMerge`       | object           | `state` is `unavailable`, `available` (only pending required checks block the merge, and the token may turn auto-merge on) or `enabled`, which also has `method` (string or `null`) and `canDisable` (boolean).                             |
| `unpushedCommits` | object or `null` | Local commits on `branch` that the pull request doesn't have, `count` of them (`null` when the branch has no upstream), and the `label` Zed's Merge button shows. Merging or enabling auto-merge then needs `confirmUnpushedCommits: true`. |

`_zed/merge_pull_request` and `_zed/enable_auto_merge` take a `method` from `allowedMethods` and the `headSha`. Set `confirmUnpushedCommits` to `true` only after the user agreed to merge without the unpushed commits, as with the merge dialog's Merge without them checkbox. The Host reads the merge options from GitHub again and refuses, with the message for the user, when:

- the method isn't allowed: `The repository doesn't allow "Create a merge commit".`
- for `_zed/merge_pull_request`, there's a `blocker`; its `description` is the message, such as `Waiting for required checks.`
- for `_zed/enable_auto_merge`, `autoMerge` isn't `available`: `Auto-merge isn't available: GitHub offers it only while required checks are pending.`
- there are unpushed commits and `confirmUnpushedCommits` isn't `true`: `2 commits not pushed on fix-login. The pull request doesn't have them. Confirm merging without them.` The unpushed commits are counted again when the request arrives.
- for `_zed/disable_auto_merge`, auto-merge is off (`Auto-merge isn't on for this pull request.`) or the token can't turn it off.

A merge or auto-merge sets the method as the repository's default, as in Zed. Deleting the branch on GitHub after a merge isn't available from a device.

### Pull request errors

The pull request methods fail with:

- `-32002` when there's no Thread with this session ID, or the pull request isn't one of the Thread's: `octo/app#99 isn't linked to this Thread.` Pull requests of archived Threads, and all pull requests while the GitHub integration is turned off, count as not linked.
- `-32603` with the message Zed shows in the same case otherwise, for example: no GitHub token for the host, GitHub couldn't be reached, `octo/app#12 has no unresolved Review Conversations.`, an ID that isn't on the pull request (`octo/app#12 has nothing with the ID PRRT_kwDOexample. It may have been deleted.`), `No checks failed on octo/app#12.`, `The reply is empty.`, `This Review Conversation no longer exists on GitHub.`, `You don't have permission to resolve this Review Conversation: ...`, `octo/app#12 isn't watched.`, a refused merge as listed in [Merging](#merging), `New commits were pushed to the pull request after Zed loaded it. Review them and try again.` when `headSha` is no longer the head, or `GitHub couldn't merge the pull request: ...` with GitHub's reason.

## ACP errors

| Code     | When                                                                                                                                                                                                                                                                         |
| -------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `-32002` | There's no Thread with this session ID, or it's a draft. For `session/prompt` and `session/set_config_option`, also when the device hasn't loaded the Thread. For `session/new`, there's no such Project. For the pull request methods, the pull request isn't the Thread's. |
| `-32602` | `session/new` names an agent that isn't in `_zed/agents`, or names none when Zed has no agent to use, or `session/set_config_option` names an option the Thread doesn't have.                                                                                                |
| `-32050` | The Thread's Project is on a remote computer that Zed can't reach now. `message` says what the user can do; `data.host` names the computer and `data.reason` is a reason from [Unavailable remote Projects](#unavailable-remote-projects).                                   |
| `-32603` | Anything else, such as an agent that can't load saved Threads, or a GitHub request that failed. `message` is written for the user.                                                                                                                                           |

## Versioning

- A QR payload with a new `version` may change any field. The app should ask the user to update when it sees a version it doesn't know.
- The HTTP paths carry their version (`/v1/...`). The Host adds a new path rather than changing these.
- ACP negotiates its own protocol version in `initialize`.
- Zed's own `_zed/*` methods, notifications and `_meta.zed` fields are only ever added to. An existing method keeps its params, its result and its errors; new fields can appear in results and notifications, so ignore fields you don't know. A device can't tell from `initialize` which `_zed/*` methods a Host has: an older Host answers a method it doesn't know with an error, so treat that as "not available on this computer".
