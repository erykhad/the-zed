---
title: How This Fork Differs
description: "What erykhad/the-zed removes from and adds to upstream Zed, and how to build, check and release it."
---

# How This Fork Differs

[erykhad/the-zed](https://github.com/erykhad/the-zed) is upstream [Zed](https://github.com/zed-industries/zed) without Zed Industries' hosted services. This page covers what was removed and added, and how to work in the tree. For the general crate tour, see [Developing Zed](../development.md).

## Removed

| Area                | What's gone                                                                                                               | Crates deleted                                                                                        |
| ------------------- | ------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------- |
| Collaboration       | Calls, channels, shared projects, the collab server and its peer layer                                                    | `call`, `channel`, `collab`, `collab_ui`, `livekit_api`, `livekit_client`, `proxy_handshake`          |
| Zed cloud           | The Zed model provider, plans, organizations, billing, account pages, data-retention consent, web search, account sign-in | `cloud_llm_client`, `language_models_cloud`, `web_search`, `web_search_providers`, `cloud_api_client` |
| Edit prediction     | Cloud Zeta, Ollama predictions, the Zeta prompt formats and their eval tooling                                            | `edit_prediction_cli`, `edit_prediction_metrics`                                                      |
| Telemetry           | Event collection, hang reporting, and the docs site's analytics and consent banner                                        | `telemetry`, `telemetry_events`, `hang_telemetry`                                                     |
| Feature flags       | The staff and feature-flag system. Features that were behind flags are now always on                                      | `feature_flags`, `feature_flags_macros`                                                               |
| Upstream automation | Zed's CI, release, deployment and community workflows, and tooling used only by them                                      | None                                                                                                  |

Edit prediction still works with GitHub Copilot, Codestral, Mercury and any OpenAI-compatible server (`edit_predictions.provider`).

MCP servers that use OAuth register through Dynamic Client Registration, or a `client_id` pre-registered in settings. Upstream Zed also identifies itself with a client metadata document hosted on zed.dev; the fork doesn't, so authorization servers that support only that method need a pre-registered `client_id`.

### Still using zed.dev

The extension store browses, installs and updates extensions through Zed's extension API on zed.dev (`extension_host`, with the URL taken from the `server_url` setting), so the fork stays compatible with Zed's extensions and themes. `cloud_api_types` keeps only the extension API types for this.

## Added

- **Help links point at this repository.** Links in the app open pages under `docs/src` on GitHub, built by `release_channel::docs_url`.
- **Updates from this fork's GitHub releases.** `auto_update` downloads and installs the newest release that has the current platform's installer. Releases are tagged `v<version>-g<7-character commit>`, and a release counts as newer when it was built from a different commit. Set `ZED_RELEASES_REPOSITORY` at build time to point a build at a different repository.
- **Claude Code usage in the status bar** (`claude_usage` crate). It reads Claude Code's own OAuth credentials and shows the 5-hour and weekly limits. It never refreshes the token itself. Turn it off with `status_bar.claude_usage_button`.
- **Paired Devices** (`paired_devices` crate). A phone running the mobile app pairs with Zed by scanning a QR code, then connects over the user's Tailscale tailnet and speaks ACP with Zed as the agent. Zed listens only on its tailnet address. See [Paired Devices](../ai/paired-devices.md) and the [Paired Devices API](./paired-devices-api.md).
- **A per-thread sandbox toggle** in the agent panel. The sandbox lock menu can turn terminal sandboxing off for one thread. The choice is saved with the thread.
- **Release workflows**: `fork_release`, `release_linux`, `release_macos` and `release_windows` in `.github/workflows`, all started by hand. [Publishing a release](https://github.com/erykhad/the-zed#publishing-a-release) in the README describes them.

## Building and checking

The toolchain is pinned in `rust-toolchain.toml`. Platform setup is in [macOS](./macos.md), [Linux](./linux.md) and [Windows](./windows.md).

The workspace has over 230 crates. Build and check only the crates you change:

```sh
cargo run                                  # debug build of the editor
cargo check -p auto_update -p title_bar    # only the crates you touched
./script/clippy -p auto_update             # clippy with --deny warnings; also runs cargo-shear and typos if installed
cargo test -p auto_update
cargo nextest run -p auto_update           # if you use nextest; config is in .config/nextest.toml
```

Without `-p`, `./script/clippy` checks the entire workspace.

To list the crates changed on your branch:

```sh
git diff --name-only main... | grep -oE '^crates/[^/]+' | sort -u
```

**No CI runs on pull requests.** The fork only has the manual release workflows, so run the commands above for every crate you change before merging.

## Things the compiler won't catch

When you delete a crate, setting or action, also check these files:

- `corgi.toml`: the sandboxed build config names packages in `[extra-inputs]`, `[env.*].packages` and `[libraries]`.
- `.config/typos.toml`: excluded paths.
- `assets/keymaps/*.json` and `assets/settings/default.json`: action names and settings keys.
- `docs/src`: links and `{#action ...}` references.

The release asset names are a contract between `script/bundle-*`, `.github/workflows/release_*.yml` and `auto_update` (`app_asset_name` and `release_asset_name`). The tests `test_app_asset_names_match_release_workflows` and `test_release_asset_names_match_bundle_scripts` cover them, so update all three places together.

## Settings and data are shared with Zed

The fork uses the same configuration directory as upstream Zed (`~/.config/zed` on macOS and Linux). Someone switching from Zed keeps their settings, keymaps, threads and databases. That's why settings migrations (`migrator`) and data migrations stay, even though the fork has no users of its own yet.

## Taking changes from upstream

Upstream fixes are cherry-picked onto a branch and merged in one pull request, as in [#7](https://github.com/erykhad/the-zed/pull/7). Keep fork changes small and isolated so these picks apply cleanly. If a pick depends on removed code, such as `client::telemetry` or `feature_flags`, drop that part rather than bringing the code back.
