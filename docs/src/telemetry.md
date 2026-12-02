---
title: Telemetry
description: "Zed does not collect or upload telemetry."
---

# Telemetry in Zed

Zed does not collect or upload usage metrics, crash reports, hang reports, or
AI feedback.

## What Still Leaves Your Machine {#network}

Signing in and requests to a model provider you configure contact those
services.

When `auto_update` is on, Zed checks this fork's GitHub releases for a newer
version, and downloads and installs it. See [Update Zed](./update.md).

Browsing, installing and updating extensions uses Zed's extension registry on
zed.dev.

Connecting to a remote host downloads the remote server from this fork's GitHub
releases, unless you build and upload it yourself. See
[Remote Development](./remote-development.md).

## Crash Reports {#crash-reports}

When Zed crashes, it writes a minidump and a metadata file to your logs folder.
These files stay on your machine. See
[Debugging Crashes](./development/debugging-crashes.md).
