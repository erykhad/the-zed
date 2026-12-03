---
title: Paired Devices
description: Pair a phone with Zed over your Tailscale tailnet, so that it can reach this computer's agent Threads.
---

# Paired Devices

A Paired Device is a phone, running the mobile app, that you've paired with Zed on this computer. Zed is then the phone's Host: the phone connects to it over your own [Tailscale](https://tailscale.com) tailnet, with no hosted relay or account in between.

> **Note:** Pairing, connecting, revoking, watching, starting and steering Threads, and answering permission prompts work today.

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

## Watch Threads from the phone

A Paired Device lists every Thread the threads sidebar knows, in every Project, whether or not the Project has a window open. Archived Threads are left out. Each Thread shows its Project and whether it's running, waiting for permission, idle or failed, and the phone hears about status changes as they happen.

Opening a Thread on the phone shows its whole history, then its messages, tool calls and diffs live as the agent works. The phone can also list the files the Thread has changed. If the Thread's Project has no window, Zed opens the Project in the background without showing a window. Zed keeps it open while the phone has one of its Threads open or one of them is running, and closes it afterwards.

Threads in SSH, WSL and Docker Projects are included. If Zed isn't connected to the remote computer and reconnecting needs a password or passphrase, the phone can't open its Threads. Connect to it from Zed on this computer, then try again.

## Steer and approve from the phone

From a Thread open on the phone, you can:

- **Send a message.** If the Thread is idle, the message starts the agent's next turn. If it's running, the message waits in the Thread's queue, which shows both in Zed's agent panel and on every phone with the Thread open. Queued messages go out in order as each turn ends, as they do when you queue them in Zed.
- **Stop the Thread.** This works like the agent panel's Stop button: the agent stops, and queued messages wait until you send another message.
- **Answer permission prompts** with allow once, always allow, or deny. "Always allow" from the phone has the same effect as in Zed. For terminal commands, choosing which command patterns to always allow needs the computer.

A permission prompt shows in the agent panel and on every phone with the Thread open. The first answer, from any of them, wins, and the prompt disappears from the others. Several phones and the agent panel can show the same Thread at once.

## Start Threads from the phone

The phone lists every Project Zed knows: the Projects in **Open Recent**, local and remote, grouped the same way, plus the Projects of your Threads. It also lists the agents you can use: Zed's agent and the external agents configured in your settings.

Pick a Project and an agent to start a Thread, then send it its first message. Where the agent offers a choice of model or mode, the phone can change it, as the agent panel can.

If the Project has no window, Zed opens it in the background without showing a window. The new Thread shows up in the threads sidebar and on your other phones once it has its first message. Open the Project in Zed later to see the Thread in the agent panel, while it's still running or open on a phone.

In a Thread whose Project has no window, Zed's agent can't start a Thread in a new git worktree, because that opens a new workspace in the window. The agent gets an error asking you to open the Project in Zed. It can still start other Threads in the same Project.

Starting a Thread in a remote Project needs the same connection as opening one of its Threads: if reconnecting needs a password or passphrase, connect from Zed on this computer first.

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
