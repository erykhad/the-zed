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
  "pairing_code": "3q2-7wEXAMPLEcodeAAAAA"
}
```

| Field            | Type             | Meaning                                                                                    |
| ---------------- | ---------------- | ------------------------------------------------------------------------------------------ |
| `version`        | number           | Payload version. Refuse versions you don't know. This page describes version 1.            |
| `host_name`      | string           | The computer's name on the tailnet. Show it to the user.                                   |
| `tailnet_ipv4`   | string           | The Host's Tailscale IPv4 address. Connect to this.                                        |
| `magic_dns_name` | string or `null` | The Host's MagicDNS name, without a trailing dot. `null` when the tailnet has no MagicDNS. |
| `port`           | number           | The port the Host listens on.                                                              |
| `pairing_code`   | string           | A one-time code for the Pairing request.                                                   |

A pairing code works once, for 10 minutes, and only while the dialog that shows it is open.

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

In the `initialize` response, `agentInfo` introduces the Host: `name` is `zed`, `title` is the Host's name on the tailnet, and `version` is Zed's version. It lists no `authMethods`, because the device token already authenticated the connection. The Host doesn't offer sessions, which will carry Threads, yet.

## Versioning

- A QR payload with a new `version` may change any field. The app should ask the user to update when it sees a version it doesn't know.
- The HTTP paths carry their version (`/v1/...`). The Host adds a new path rather than changing these.
- ACP negotiates its own protocol version in `initialize`.
