---
title: Update Zed
description: "Zed downloads and installs new releases of this fork from its GitHub releases."
---

# Update Zed

Zed updates itself from this fork's [GitHub Releases](https://github.com/erykhad/the-zed/releases). It downloads and installs a newer release, then asks you to restart.

## Update checks

By default, Zed checks for a newer release when it starts and then every hour. A release counts as newer when it was built from a different commit than the version you're running.

When a newer release includes an installer for your platform, Zed downloads it, checks it against the SHA-256 digest GitHub publishes for it, and installs it. The title bar shows the progress. When the update is installed, a **Restart to Update** button appears in the title bar.

On macOS and Linux, updating requires `rsync`.

To check right away, run {#action auto_update::Check} from the Command Palette.

## How to check your current version

To check which version of Zed you're using:

Open the Command Palette (Cmd+Shift+P on macOS, Ctrl+Shift+P on Linux/Windows).

Type and select {#action zed::About}. A modal will appear with your version information.

## How to control update checks

To turn off automatic updates, open the Settings Editor (Cmd ,) and find `Auto Update` under General Settings.
