---
title: Feedback and Training Data - Zed
description: Zed does not send AI feedback ratings or Edit Prediction training data.
---

# Feedback and Training Data

Zed does not send AI feedback ratings, conversation threads, or Edit Prediction
training data.

For the broader request path and provider data boundaries, see
[AI Privacy](./privacy-and-security.md).

## Response Ratings and Feedback {#ai-feedback-with-ratings}

The Agent Panel and Inline Assistant have no rating or feedback controls, and
Zed does not send your conversation threads anywhere for review.

## Edit Prediction Training Data {#edit-predictions}

Zed does not collect Edit Prediction training data, and there is no setting to
turn it on. Edit Prediction setup and provider configuration live on the
[Edit Prediction](./edit-prediction.md) page.

### File Exclusions {#file-exclusions}

Zed never requests edit predictions for files matching
[`edit_predictions.disabled_globs`](../reference/all-settings.md#edit-predictions).
The defaults are:

```json [settings]
{
  "edit_predictions": {
    "disabled_globs": [
      "**/.env*",
      "**/*.pem",
      "**/*.key",
      "**/*.cert",
      "**/*.crt",
      "**/.dev.vars",
      "**/secrets.yml"
    ]
  }
}
```

You can exclude additional paths or file extensions in your Zed settings file
([how to edit](../configuring-zed.md#settings-files)):

```json [settings]
{
  "edit_predictions": {
    "disabled_globs": ["secret_dir/*", "**/*.log"]
  }
}
```

## Applicable Terms {#applicable-terms}

See the [Zed Terms of Service](https://zed.dev/terms) for more.
