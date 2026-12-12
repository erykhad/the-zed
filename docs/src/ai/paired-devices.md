# Paired Devices

A Paired Device is a phone, running the mobile app, that you've paired with Zed on this computer. Zed is then the phone's Host: the phone connects to it over your own [Tailscale](https://tailscale.com) tailnet, with no hosted relay or account in between.

> **Note:** Pairing, connecting, revoking, watching, starting and steering Threads, and answering permission prompts work today.

## Before you start

- Install Tailscale on this computer and sign in to your tailnet.
- Install the mobile app on your phone. It's a separate project from Zed. The phone doesn't need the Tailscale app: Pairing adds it to your tailnet.

Open **Settings → AI → Paired Devices**. The Tailscale section shows whether Tailscale is running and signed in, and this computer's tailnet address. Until it is, and until you've done the one-time setup below, **Pair a Device** is turned off and the page says what's missing.

## Set up Tailscale once

Pairing puts the phone on your tailnet with a single-use key that Zed creates, and Revoke takes it off again. Zed does both with a Tailscale OAuth client that you create once. The **Tailscale Setup** section of the Paired Devices page walks you through it:

1. **Allow Paired Devices in your tailnet policy.** Copy the snippet from the page and click **Open Access Controls**. Add the snippet's entries to your tailnet policy file, merging them into any `tagOwners` and `grants` it already has. They declare the tag `tag:zed-paired-device` and let devices with it reach only Zed's port on this computer. The rule restricts nothing until you remove the default rule that allows all traffic, which a new tailnet's policy has.
2. **Create an OAuth client.** Click **Open Trust Credentials** and add an OAuth credential. Give it write access to the `auth_keys` and `devices:core` scopes, and choose the tag `tag:zed-paired-device`. Tailscale offers the tag only once it's in your policy, which is why step 1 comes first.
3. **Enter the client's ID and secret** and click **Save and Check**. Zed checks them by creating a key and deleting it, and tells you if Tailscale refuses them.

Zed keeps the client's ID and secret in your operating system's credential store, never in settings files. **Remove** forgets them.

Zed never edits your tailnet policy. It uses the client only to create and delete Pairing keys and to remove revoked phones.

## Pair a device

1. Click **Pair a Device** on the Paired Devices page, or run `paired devices: pair device` from the command palette.
2. Scan the QR code with the mobile app.
3. The dialog closes and Zed shows the phone's name once Pairing succeeds.

The code in the QR code works once, for 10 minutes, and only while the dialog is open. Closing the dialog makes it useless, so a photo of an old code can't pair anything. If the code expires, click **Show New Code**.

The QR code also holds a fresh Tailscale key that adds the phone to your tailnet. The key works once, is approved in advance, gives the phone the tag `tag:zed-paired-device`, and expires as soon as Tailscale allows. Zed deletes it from your tailnet when the dialog closes, whether or not a phone used it. The phone stays on the tailnet after the key is gone.

You can pair the same phone with several computers. Each computer is its own Host.

## Manage paired devices

The Paired Devices page lists each device with its name, when it was paired, and when it was last connected.

**Revoke** removes a device at once. Zed closes the device's open connection and rejects its later ones, and removes the phone from your tailnet. If Zed can't remove it, it says so; remove the phone in Tailscale's admin console. That happens when the OAuth client was deleted, or when Zed doesn't know which tailnet device the phone is: Zed records the device at Pairing only if it has the tag `tag:zed-paired-device`, so that Revoke never removes one of your other machines. If Zed can't update its list of devices, the device stays paired and Zed says so. To use the phone again, pair it again.

## Watch Threads from the phone

A Paired Device lists every Thread the threads sidebar knows, in every Project, whether or not the Project has a window open. Archived Threads are left out. Each Thread shows its Project and whether it's running, waiting for permission, idle or failed, and the phone hears about status changes as they happen.

Opening a Thread on the phone shows its whole history, then its messages, tool calls, diffs and the agent's plan live as the agent works. The phone can also list the files the Thread has changed. If the Thread's Project has no window, Zed opens the Project in the background without showing a window. Zed keeps it open while the phone has one of its Threads open or one of them is running, and closes it afterwards.

Threads in SSH, WSL and Docker Projects are included. If Zed isn't connected to the remote computer and reconnecting needs a password or passphrase, or a window lost its connection to it, the phone marks the Project unavailable and can't open its Threads. Connect to it from Zed on this computer, then try again.

## Steer and approve from the phone

From a Thread open on the phone, you can:

- **Send a message.** If the Thread is idle, the message starts the agent's next turn. If it's running, the message waits in the Thread's queue, which shows both in Zed's agent panel and on every phone with the Thread open. Queued messages go out in order as each turn ends, as they do when you queue them in Zed. A message that starts with one of the agent's built-in commands runs the command first and sends the rest when it's done.
- **Stop the Thread.** This works like the agent panel's Stop button: the agent stops, and queued messages wait until you send another message.
- **Answer permission prompts** with allow once, always allow, or deny. "Always allow" from the phone has the same effect as in Zed. For terminal commands, choosing which command patterns to always allow needs the computer.

A permission prompt shows in the agent panel and on every phone with the Thread open, including prompts from the Thread's subagents. The first answer, from any of them, wins, and the prompt disappears from the others. Several phones and the agent panel can show the same Thread at once.

## Start Threads from the phone

The phone lists every Project Zed knows: the Projects in **Open Recent**, local and remote, grouped the same way, plus the Projects of your Threads. It also lists the agents you can use: the agents configured in your settings.

Pick a Project and an agent to start a Thread, then send it its first message. Where the agent offers a choice of model or mode, the phone can change it, as the agent panel can. If the phone doesn't name an agent, the Thread uses the one a new Thread in Zed's agent panel would use: the agent you used last, then the first agent in your `agent_servers` settings, by ID.

If the Project has no window, Zed opens it in the background without showing a window. The new Thread shows up in the threads sidebar and on your other phones once it has its first message. Open the Project in Zed later to see the Thread in the agent panel, while it's still running or open on a phone.

Starting a Thread in a remote Project needs the same connection as opening one of its Threads: if reconnecting needs a password or passphrase, connect from Zed on this computer first.

## Pull requests on the phone

If a Thread has [GitHub pull requests](../github-pull-requests.md), the phone shows them with the Thread: number, state, checks, how many Review Conversations are unresolved and whether the Thread [watches](../github-pull-requests.md#watch-a-pull-request) it, updated as Zed sees them change. From a Thread, the phone can read the pull request's Review Conversations and PR Comments, and its checks with the end of each failed GitHub Actions job's log.

**Send to agent** and **Fix with Agent** on the phone put the same message Zed would prepare into the phone's message box, so you can read it, change it and send it. A Thread offers only its own pull requests.

The phone can also act on a Thread's pull requests: resolve, unresolve and reply to Review Conversations, merge or turn auto-merge on and off, and turn the Thread's [Watch](../github-pull-requests.md#watch-a-pull-request) and its [failed-checks option](../github-pull-requests.md#wake-on-failed-checks) on or off. Each action runs the same checks as in Zed and fails with the same message. Merging with local commits the pull request doesn't have asks you to confirm first, as in Zed. Turning the Watch on moves it from another Thread with the same notice, and changes made on the phone show in Zed right away, and the other way round.

Zed makes every GitHub request with the token on this computer; the phone never talks to GitHub and needs no token of its own.

## Zed keeps running while a device is paired

While at least one device is paired, closing Zed's last window doesn't quit Zed, on any platform. Zed keeps running without windows, so your Threads keep going after you leave your desk. Closing a project window also leaves that project's running Threads running. Reopen the project to see them in the agent panel again.

There's no tray icon. To get a window back, launch Zed again from the Start menu, the Dock, your application launcher or the `zed` command. The new launch opens a window in the Zed that's already running.

Quit (`zed: quit`) still stops Zed and every Thread. With no paired devices, closing the last window quits Zed as usual, which on macOS follows the [`on_last_window_closed`](../reference/all-settings.md#on-last-window-closed) setting. Revoking the last device turns this off again.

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
