# Telemetry in Zed

Zed does not collect or upload usage metrics, crash reports, hang reports, or
AI feedback.

## What Still Leaves Your Machine

These are all the requests Zed itself makes over the network:

- **Updates.** When `auto_update` is on, Zed checks this fork's GitHub releases
  when it starts and then every hour, and downloads and installs a newer
  release. See [Update Zed](./update.md).
- **Extensions.** Browsing, installing and updating extensions uses Zed's
  extension registry on zed.dev. Zed checks for extension updates when it
  starts. Installing a dev extension downloads the WASI SDK from GitHub to
  build it. Extensions can download their own language servers and tools.
- **Language servers and tools.** Zed downloads the language servers, debug
  adapters and Node.js it needs when it first needs them, and checks for newer
  versions, from GitHub releases, the npm registry, PyPI and nodejs.org.
  These programs then run as their own processes and can make their own
  requests.
- **ACP registry.** Zed fetches the agent list from
  `cdn.agentclientprotocol.com` when you open the registry, and at most once an
  hour when an agent installed from it starts. Installing or updating an agent
  downloads it from the address the registry lists, or through npm.
- **External agents and Terminal Threads.** They run as their own processes
  and send their own requests, under their own terms. See
  [AI Privacy](./ai/privacy-and-security.md).
- **MCP servers.** Zed connects to the remote MCP servers you add, and to their
  authorization servers when they use OAuth.
- **Claude usage.** When `status_bar.claude_usage_button` is on and you're
  signed in to Claude Code, Zed sends your Claude Code access token to
  `api.anthropic.com` every 5 minutes, and after a Claude Agent reply, with at
  least a minute between checks.
- **Tailscale.** When you save a Tailscale OAuth client for
  [Paired Devices](./ai/paired-devices.md), Zed calls the Tailscale API at
  `api.tailscale.com` to check the client, to create and delete the key in the
  Pairing QR code, and to remove a revoked phone from your tailnet.
- **GitHub Copilot.** Unless AI is turned off (`disable_ai`), Zed installs
  Copilot's language server from npm and runs it. Once you sign in to Copilot,
  that server sends your editing context to GitHub for
  [edit predictions](./ai/edit-prediction.md).
- **Git.** Git commands, such as fetch, pull, push and clone, contact your
  remotes. Commit details can look up the author's avatar through the GitHub
  or Gitee API, and load the avatar image.
- **Remote development.** Connecting to a remote host downloads the remote
  server from this fork's GitHub releases, unless you build and upload it
  yourself. See [Remote Development](./remote-development.md).
- **Dev containers.** Building a dev container pulls its images, features and
  templates from their registries.
- **Images.** Markdown previews load images from the web addresses they
  reference, and the ACP registry loads agent icons.

## Crash Reports

When Zed crashes, it writes a minidump and a metadata file to your logs folder.
These files stay on your machine. See
[Debugging Crashes](./development/debugging-crashes.md).
