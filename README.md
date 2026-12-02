# Zed

> This is [erykhad/the-zed](https://github.com/erykhad/the-zed), a fork of [zed-industries/zed](https://github.com/zed-industries/zed). It is maintained separately. Official installers and upstream issues stay on [zed.dev](https://zed.dev) and `zed-industries/zed`.

Zed is a high-performance code editor from the creators of [Atom](https://github.com/atom/atom) and [Tree-sitter](https://github.com/tree-sitter/tree-sitter).

This fork removes Zed Industries' hosted services: collaboration (calls, channels and shared projects), the Zed account (sign-in, models, plans and billing), cloud edit prediction, telemetry, and feature flags. It adds updates from this repository's releases, a Claude Code usage indicator in the status bar, and a per-thread agent sandbox toggle. See [How this fork differs](./docs/src/development/fork.md) for details.

---

### Installation

Download a build of this fork from [Releases](https://github.com/erykhad/the-zed/releases).

| Platform              | File                       |
| --------------------- | -------------------------- |
| Windows (x86_64)      | `Zed-x86_64.exe`           |
| macOS (Apple silicon) | `Zed-aarch64.dmg`          |
| Linux (x86_64)        | `zed-linux-x86_64.tar.gz`  |
| Linux (aarch64)       | `zed-linux-aarch64.tar.gz` |

Each release also includes `zed-remote-server-*` files, which Zed downloads automatically for remote development. Installed builds check this repository's releases for updates.

On macOS and Linux you can also install the latest release from a terminal with [`script/install.sh`](./script/install.sh).

Release builds are not code signed unless signing is set up (see [Code signing](#code-signing)). On Windows, SmartScreen may warn before the installer runs: choose **More info** → **Run anyway**. On macOS, Gatekeeper blocks the app on first launch: allow it under **System Settings** → **Privacy & Security**, or run `xattr -dr com.apple.quarantine /Applications/Zed.app`.

#### Publishing a release

Releases are built by GitHub Actions workflows, all started manually from the [Actions](https://github.com/erykhad/the-zed/actions) tab with **Run workflow**:

| Workflow | Builds |
| --- | --- |
| [`fork_release`](./.github/workflows/fork_release.yml) | Every platform below, then publishes one release |
| [`release_windows`](./.github/workflows/release_windows.yml) | Windows x86_64 |
| [`release_macos`](./.github/workflows/release_macos.yml) | macOS Apple silicon |
| [`release_linux`](./.github/workflows/release_linux.yml) | Linux x86_64 and aarch64 |

Every workflow adds its files to the release for the commit it runs on, tagged `v<version>-g<short SHA>`, and marks that release as latest. A platform that fails to build doesn't block the others, and you can re-run one platform's workflow later to add or replace its files in the same release. To release several platforms at once, use `fork_release` rather than starting the single-platform workflows together, so they don't each create a release for the same commit.

#### Code signing

Signing is optional. Each platform is signed when its secrets and variables are set under **Settings** → **Secrets and variables** → **Actions**, and is left unsigned otherwise.

**macOS** needs a paid Apple Developer account:

1. In Xcode or on [developer.apple.com](https://developer.apple.com/account/resources/certificates/list), create a **Developer ID Application** certificate. Export it from Keychain Access as a `.p12` file with a password.
2. In [App Store Connect](https://appstoreconnect.apple.com/access/integrations/api), create an API key for notarization and download the `.p8` file.
3. Add these to the repository:

| Name | Type | Value |
| --- | --- | --- |
| `MACOS_SIGNING_IDENTITY` | Variable | The certificate's full name, for example `Developer ID Application: Jane Doe (ABCDE12345)`. `security find-identity -v -p codesigning` lists it. |
| `MACOS_CERTIFICATE` | Secret | The `.p12` file, base64 encoded (`base64 -i cert.p12`) |
| `MACOS_CERTIFICATE_PASSWORD` | Secret | The `.p12` password |
| `APPLE_NOTARIZATION_KEY` | Secret | The contents of the `.p8` file |
| `APPLE_NOTARIZATION_KEY_ID` | Secret | The API key's ID |
| `APPLE_NOTARIZATION_ISSUER_ID` | Secret | The issuer ID shown above the API keys list |

**Windows** uses [Azure Trusted Signing](https://learn.microsoft.com/azure/trusted-signing/). After creating a Trusted Signing account and certificate profile, plus an app registration with the *Trusted Signing Certificate Profile Signer* role on it, add:

| Name | Type | Value |
| --- | --- | --- |
| `AZURE_SIGNING_TENANT_ID` | Secret | The app registration's tenant ID |
| `AZURE_SIGNING_CLIENT_ID` | Secret | The app registration's client ID |
| `AZURE_SIGNING_CLIENT_SECRET` | Secret | A client secret for the app registration |
| `AZURE_SIGNING_ACCOUNT_NAME` | Variable | The Trusted Signing account name |
| `AZURE_SIGNING_CERT_PROFILE_NAME` | Variable | The certificate profile name |
| `AZURE_SIGNING_ENDPOINT` | Variable | The account's endpoint, for example `https://weu.codesigning.azure.net/` |

The Windows 11 Explorer context menu entry ships as a package that must be signed by the publisher it declares, so it only installs from signed builds. To enable it with your certificate, set `Publisher` in `crates/explorer_command_injector/AppxManifest.xml` to your certificate's subject. Then replace the publisher ID at the end of the stable `AppxFullName` in `script/bundle-windows.ps1` (`japxn1gcva8rg`) with the one Windows derives from that subject.

You can also build from source using the guides under [Developing Zed](#developing-zed).

### Developing Zed

- [Building Zed for macOS](./docs/src/development/macos.md)
- [Building Zed for Linux](./docs/src/development/linux.md)
- [Building Zed for Windows](./docs/src/development/windows.md)

See the [development docs](./docs/src/development.md) for how the codebase is put together, and [How this fork differs](./docs/src/development/fork.md) for the fork's scope and the commands to check only the crates you change. There is no CI on pull requests, so run those checks before merging.

AI coding agents should start with [`AGENTS.md`](./AGENTS.md).

### Licensing

Zed source code is licensed primarily under GPL-3.0-or-later, with Apache-2.0 components where marked.

License information for third party dependencies must be correctly provided for release builds to pass.

We use [`cargo-about`](https://github.com/EmbarkStudios/cargo-about) to automatically comply with open source licenses. The `script/bundle-*` scripts run it, so a license problem fails the release build. If it fails, check the following:

- Is it showing a `no license specified` error for a crate you've created? If so, add `publish = false` under `[package]` in your crate's Cargo.toml.
- Is the error `failed to satisfy license requirements` for a dependency? If so, first determine what license the project has and whether this system is sufficient to comply with this license's requirements. If you're unsure, ask a lawyer. Once you've verified that this system is acceptable add the license's SPDX identifier to the `accepted` array in `script/licenses/zed-licenses.toml`.
- Is `cargo-about` unable to find the license for a dependency? If so, add a clarification field at the end of `script/licenses/zed-licenses.toml`, as specified in the [cargo-about book](https://embarkstudios.github.io/cargo-about/cli/generate/config.html#crate-configuration).
