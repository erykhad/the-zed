---
title: Install Zed - macOS, Linux, Windows
description: Download and install this fork of Zed on macOS, Linux, or Windows from its GitHub releases.
---

# Installing Zed

## Download Zed

This fork publishes its builds on [GitHub Releases](https://github.com/erykhad/the-zed/releases). The installers on zed.dev, Homebrew and winget install official Zed, not this fork.

| Platform              | File                       |
| --------------------- | -------------------------- |
| macOS (Apple silicon) | `Zed-aarch64.dmg`          |
| Windows (x86_64)      | `Zed-x86_64.exe`           |
| Linux (x86_64)        | `zed-linux-x86_64.tar.gz`  |
| Linux (aarch64)       | `zed-linux-aarch64.tar.gz` |

Intel Macs and Windows on Arm have no release build. [Build Zed from source](./development.md) for those.

Once installed, Zed downloads and installs new releases itself. See [Update Zed](./update.md).

### macOS

Download `Zed-aarch64.dmg`, open it, and drag Zed to your Applications folder.

Release builds may not be code signed, in which case Gatekeeper blocks the first launch. Allow Zed under **System Settings** → **Privacy & Security**, or run:

```sh
xattr -dr com.apple.quarantine /Applications/Zed.app
```

The [installation script](#linux) also works on macOS, where it installs into `/Applications`.

### Windows

Download and run `Zed-x86_64.exe`.

Release builds may not be code signed, in which case SmartScreen warns before the installer runs. Choose **More info** → **Run anyway**.

### Linux

The installation script downloads the latest release and installs it into `~/.local`:

```sh
curl -f https://raw.githubusercontent.com/erykhad/the-zed/main/script/install.sh | sh
```

To install a specific release, set `ZED_VERSION` to its tag:

```sh
curl -f https://raw.githubusercontent.com/erykhad/the-zed/main/script/install.sh | ZED_VERSION=v0.230.0-gabc1234 sh
```

This script supports `x86_64` and `AArch64`, as well as common Linux distributions: Ubuntu, Arch, Debian, RedHat, CentOS, Fedora, and more.

If Zed is installed using this installation script, it can be uninstalled at any time by running the shell command `zed --uninstall`. The shell will then prompt you whether you'd like to keep your preferences or delete them. After making a choice, you should see a message that Zed was successfully uninstalled.

If this script is insufficient for your use case, you run into problems running Zed, or there are errors in uninstalling Zed, please see our [Linux-specific documentation](./linux.md).

## System Requirements

### macOS

Zed requires macOS 12.0 (Monterey) or later.

| Version            | Codename    | Apple Status   | Zed Status          |
| ------------------ | ----------- | -------------- | ------------------- |
| macOS 27.x         | Golden Gate | Supported      | Supported           |
| macOS 26.x         | Tahoe       | Supported      | Supported           |
| macOS 15.x         | Sequoia     | Supported      | Supported           |
| macOS 14.x         | Sonoma      | EOL 2026-09-14 | Supported           |
| macOS 13.x         | Ventura     | EOL 2025-09-15 | Supported           |
| macOS 12.x (12.3+) | Monterey    | EOL 2024-09-16 | Supported           |
| macOS 12.0–12.2    | Monterey    | EOL 2024-09-16 | Supported           |

Apple support status and EOL dates are from [endoflife.date](https://endoflife.date/macos).

#### Mac Hardware

Zed supports machines with Intel (x86_64) or Apple (aarch64) processors that meet the above macOS requirements:

- MacBook Pro (Early 2015 and newer)
- MacBook Air (Early 2015 and newer)
- MacBook (Early 2016 and newer)
- Mac Mini (Late 2014 and newer)
- Mac Pro (Late 2013 or newer)
- iMac (Late 2015 and newer)
- iMac Pro (all models)
- Mac Studio (all models)

### Linux

Zed supports 64-bit Intel/AMD (x86_64) and 64-bit Arm (aarch64) processors.

Zed requires a Vulkan 1.3 driver and the following desktop portals:

- `org.freedesktop.portal.FileChooser`
- `org.freedesktop.portal.OpenURI`
- `org.freedesktop.portal.Secret` or `org.freedesktop.Secrets`

### Windows

Zed supports the following Windows releases:
| Version | Zed Status |
| ------------------------- | ------------------- |
| Windows 11, version 22H2 and later | Supported |
| Windows 10, version 1903 and later | Supported |

A 64-bit operating system is required to run Zed.

#### Windows Hardware

Zed supports machines with x64 (Intel, AMD) or Arm64 (Qualcomm) processors that meet the following requirements:

- Graphics: A GPU that supports DirectX 11 (most PCs from 2012+).
- Driver: Current NVIDIA/AMD/Intel/Qualcomm driver (not the Microsoft Basic Display Adapter).

### FreeBSD

Not yet available as an official download. Can be built [from source](./development/freebsd.md).

### Web

Not supported at this time. See our [Platform Support issue](https://github.com/zed-industries/zed/issues/5391).
