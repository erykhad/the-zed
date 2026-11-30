# Zed

> This is [erykhad/the-zed](https://github.com/erykhad/the-zed), a fork of [zed-industries/zed](https://github.com/zed-industries/zed). It is maintained separately. Official installers and upstream issues stay on [zed.dev](https://zed.dev) and `zed-industries/zed`.

Zed is a high-performance, multiplayer code editor from the creators of [Atom](https://github.com/atom/atom) and [Tree-sitter](https://github.com/tree-sitter/tree-sitter).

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

Release builds are not code signed. On Windows, SmartScreen may warn before the installer runs: choose **More info** → **Run anyway**. On macOS, Gatekeeper blocks the app on first launch: allow it under **System Settings** → **Privacy & Security**, or run `xattr -dr com.apple.quarantine /Applications/Zed.app`.

#### Publishing a release

Releases are built by the [`fork_release`](./.github/workflows/fork_release.yml) workflow, which is started manually:

1. Push the commit you want to release to `main`.
2. Open [Actions → fork_release](https://github.com/erykhad/the-zed/actions/workflows/fork_release.yml), click **Run workflow**, and pick the branch.
3. The workflow builds all platforms in parallel, then publishes a GitHub release tagged `v<version>-g<short SHA>` and marks it as latest.

Each commit can be released only once. To rebuild the same commit, delete its release and tag first.

You can also build from source using the guides under [Developing Zed](#developing-zed).

### Developing Zed

- [Building Zed for macOS](./docs/src/development/macos.md)
- [Building Zed for Linux](./docs/src/development/linux.md)
- [Building Zed for Windows](./docs/src/development/windows.md)

See the [development docs](./docs/src/development.md) for how the codebase is put together.

### Licensing

Zed source code is licensed primarily under GPL-3.0-or-later, with Apache-2.0 components where marked.

License information for third party dependencies must be correctly provided for CI to pass.

We use [`cargo-about`](https://github.com/EmbarkStudios/cargo-about) to automatically comply with open source licenses. If CI is failing, check the following:

- Is it showing a `no license specified` error for a crate you've created? If so, add `publish = false` under `[package]` in your crate's Cargo.toml.
- Is the error `failed to satisfy license requirements` for a dependency? If so, first determine what license the project has and whether this system is sufficient to comply with this license's requirements. If you're unsure, ask a lawyer. Once you've verified that this system is acceptable add the license's SPDX identifier to the `accepted` array in `script/licenses/zed-licenses.toml`.
- Is `cargo-about` unable to find the license for a dependency? If so, add a clarification field at the end of `script/licenses/zed-licenses.toml`, as specified in the [cargo-about book](https://embarkstudios.github.io/cargo-about/cli/generate/config.html#crate-configuration).
