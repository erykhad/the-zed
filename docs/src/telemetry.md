---
title: Telemetry
description: "Zed does not collect or upload telemetry."
---

# Telemetry in Zed

Zed does not collect or upload usage metrics, crash reports, hang reports, or
AI feedback.

## Settings {#settings}

The `telemetry` section has one option. Open the Settings Editor with
{#kb zed::OpenSettings} and search for "Anthropic Data Retention", or add this
to your settings.json:

```json [settings]
{
  "telemetry": {
    "anthropic_retention": false
  }
}
```

`anthropic_retention` defaults to `false` and controls whether requests may go
to Anthropic models that cannot be offered with Zero Data Retention. It is not
a usage report.

## What Still Leaves Your Machine {#network}

Signing in, collaboration, and requests to a model provider you configure
contact those services. A random `system_id` is sent with sign-in and hosted
model tokens so your account can tell machines apart.

When `auto_update` is on, Zed checks its release server for a newer version. It
does not download or install updates. A dot on the user menu shows the
available version.

When you use Zed's hosted edit predictions, Zed tells the service which
predictions you accepted or rejected. These reports include the prediction's
request ID, the rejection reason, and timing, but no code.

## Crash Reports {#crash-reports}

When Zed crashes, it writes a minidump and a metadata file to your logs folder.
These files stay on your machine. See
[Debugging Crashes](./development/debugging-crashes.md).

## Server-Side Metadata {#server-side-metrics}

Hosted AI and collaboration record the metadata those services need to run,
such as token counts for rate limits and billing. Prompts and code are not
stored for that billing record.

## Zed Business {#zed-business}

Zed does not send AI feedback or Edit Prediction training data, so Zed Business
data-sharing policies have nothing to restrict. See
[Data Sharing](./business/admin-controls.md#data-sharing).
