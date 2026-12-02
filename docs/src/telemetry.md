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

When `auto_update` is on, Zed checks its release server for a newer version. It
does not download or install updates. A dot on the user menu shows the
available version.

## Crash Reports {#crash-reports}

When Zed crashes, it writes a minidump and a metadata file to your logs folder.
These files stay on your machine. See
[Debugging Crashes](./development/debugging-crashes.md).
