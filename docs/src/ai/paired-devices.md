---
title: Paired Devices
description: Pair a phone with Zed over your Tailscale tailnet, so that it can reach this computer's agent Threads.
---

# Paired Devices

A Paired Device is a phone, running the mobile app, that you've paired with Zed on this computer. Zed is then the phone's Host: the phone connects to it over your own [Tailscale](https://tailscale.com) tailnet, with no hosted relay or account in between.

> **Note:** Pairing, connecting and revoking work today. Watching and controlling Threads from the phone is still being built, so a Paired Device can connect but can't list or open Threads yet.

## Before you start

- Install Tailscale on this computer and sign in to your tailnet.
- Install the mobile app on your phone. It's a separate project from Zed.
- Connect the phone to the same tailnet. A later version adds the phone to your tailnet during Pairing, so that it doesn't need the Tailscale app.

Open **Settings → AI → Paired Devices**. The Tailscale section shows whether Tailscale is running and signed in, and this computer's tailnet address. Until it is, **Pair a Device** is turned off and the page says what's missing.

## Pair a device

1. Click **Pair a Device** on the Paired Devices page, or run {#action paired_devices::PairDevice} from the command palette.
2. Scan the QR code with the mobile app.
3. The dialog closes and Zed shows the phone's name once Pairing succeeds.

The code in the QR code works once, for 10 minutes, and only while the dialog is open. Closing the dialog makes it useless, so a photo of an old code can't pair anything. If the code expires, click **Show New Code**.

You can pair the same phone with several computers. Each computer is its own Host.

## Manage paired devices

The Paired Devices page lists each device with its name, when it was paired, and when it was last connected.

**Revoke** removes a device at once. Zed closes the device's open connection and rejects its later ones. To use the phone again, pair it again.

## Zed keeps running while a device is paired

While at least one device is paired, closing Zed's last window doesn't quit Zed, on any platform. Zed keeps running without windows, so your Threads keep going after you leave your desk. Closing a project window also leaves that project's running Threads running. Reopen the project to see them in the agent panel again.

There's no tray icon. To get a window back, launch Zed again from the Start menu, the Dock, your application launcher or the `zed` command. The new launch opens a window in the Zed that's already running.

Quit ({#action zed::Quit}) still stops Zed and every Thread. With no paired devices, closing the last window quits Zed as usual, which on macOS follows the [`on_last_window_closed`](../reference/all-settings.md#on-last-window-closed) setting. Revoking the last device turns this off again.

## How Zed listens

Zed listens only on this computer's Tailscale IPv4 address, so nothing is exposed on your local network or the internet. It listens only while at least one device is paired or the Pair a Device dialog is open. The first time it listens, your operating system's firewall may ask whether to allow Zed. Allow it, or phones can't reach Zed.

Being on your tailnet isn't enough to control Zed: every connection needs the token the phone received at Pairing. Zed stores only a hash of each token. The connection is a plain WebSocket, because Tailscale already encrypts traffic on the tailnet.

## Settings

Change the port on the Paired Devices page, or in your settings file:

```json [settings]
{
  "paired_devices": {
    "port": 43210
  }
}
```

Phones remember the port they were paired with, so pair them again after you change it.

## For mobile app developers

The QR code, the Pairing request and the API are described in [Paired Devices API](../development/paired-devices-api.md).
