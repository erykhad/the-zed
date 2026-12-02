# The Host is reachable only over the tailnet

The **Host** listens only on its Tailscale address. The phone app includes Tailscale itself (TailscaleKit from `libtailscale`), so the phone doesn't need the Tailscale app. At each **Pairing**, the Host uses a Tailscale OAuth client to create a single-use, pre-approved, tagged auth key. The pairing QR code carries that key, the Host's address and a one-time pairing code. Being on the tailnet isn't enough on its own: every connection also has to present the **Paired Device**'s token. The WebSocket is plain, because Tailscale already encrypts tailnet traffic.

We kept the Host off the public internet because the API can make an agent run commands on the computer.

## Considered Options

- **Tailscale Funnel.** It gives a public HTTPS address and needs nothing on the phone. Rejected because the device token would be the only thing keeping out anyone on the internet.
- **A relay, like T3 Connect or Orca Relay.** Rejected because it's a hosted service, the kind this fork removed.
- **Same Wi-Fi only.** Rejected because it doesn't work away from home.
- **The Tailscale app on the phone.** Rejected because the user didn't want to install it.
- **Signing in to Tailscale through a browser on the phone.** This would have kept tailnet credentials out of Zed and out of the QR code. Rejected because it adds a login step to every new phone, and Tailscale labels the library API it relies on as experimental.

## Consequences

- Zed stores a Tailscale OAuth client secret that can add devices to the tailnet.
- Before the first **Pairing**, the user has to do a one-time setup in Tailscale's admin console, and Zed can't automate it. Tailscale issues API credentials only by hand, and a tag must be declared in the tailnet policy before an OAuth client can use it. Zed's settings page guides both steps: it shows the snippet to paste into the access controls, then asks for the OAuth client's ID and secret. Every Pairing after that is just showing a QR code and scanning it.
