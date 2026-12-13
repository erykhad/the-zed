# How This Fork Differs

[erykhad/the-zed](https://github.com/erykhad/the-zed) is upstream [Zed](https://github.com/zed-industries/zed) without Zed Industries' hosted services, trimmed to what its owner runs. This page summarizes what was removed and added, and how to work in the tree. For the general crate tour, see [Developing Zed](../development.md).

## Decisions

The reasons behind the fork's scope are recorded as ADRs (architecture decision records) in [`docs/adr`](../../adr):

- [No backward compatibility](../../adr/0004-no-backward-compatibility.md)
- [Upstream changes arrive by cherry-pick](../../adr/0005-upstream-changes-arrive-by-cherry-pick.md)
- [Docs are read on GitHub](../../adr/0006-docs-are-read-on-github.md)
- [AI only through external ACP agents](../../adr/0007-ai-only-through-external-acp-agents.md)
- [No Vim or Helix, and only the Zed base keymap](../../adr/0008-no-vim-or-helix-and-only-the-zed-base-keymap.md)
- [Support every Zed extension](../../adr/0009-support-every-zed-extension.md)
- [Linux, macOS and Windows only](../../adr/0010-linux-macos-and-windows-only.md)
- [GitHub through its API from the local Zed process](../../adr/0011-github-through-its-api-from-the-local-zed-process.md)

ADRs 0002, 0003 and 0012 record how Threads keep running on a Host and how Paired Devices reach it.

## Removed

| Area                | What's gone                                                                                                               | Crates deleted                                                                                        |
| ------------------- | ------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------- |
| Collaboration       | Calls, channels, shared projects, the collab server and its peer layer                                                    | `call`, `channel`, `collab`, `collab_ui`, `livekit_api`, `livekit_client`, `proxy_handshake`          |
| Zed cloud           | The Zed model provider, plans, organizations, billing, account pages, data-retention consent, web search, account sign-in | `cloud_llm_client`, `language_models_cloud`, `web_search`, `web_search_providers`, `cloud_api_client` |
| Edit prediction     | Cloud Zeta, Ollama predictions, the Zeta prompt formats and their eval tooling                                            | `edit_prediction_cli`, `edit_prediction_metrics`                                                      |
| Telemetry           | Event collection, hang reporting, and the docs site's analytics and consent banner                                        | `telemetry`, `telemetry_events`, `hang_telemetry`                                                     |
| Feature flags       | The staff and feature-flag system. Features that were behind flags are now always on                                      | `feature_flags`, `feature_flags_macros`                                                               |
| Upstream automation | Zed's CI, release, deployment and community workflows, and tooling used only by them                                      | None                                                                                                  |
| Packaging and scripts | Nix, Flatpak, FreeBSD, Docker distro testing and the corgi config, `xtask` and the dylint lints, upstream's CI cargo config, the tracked `.agents` skills, Sentry symbol upload and the `--flatpak`, `--require-sentry` and `--skip-sentry` flags in the bundle scripts, and scripts nothing in the fork runs (checks, license CSV, collab test database cleanup, build timing, one-off dev helpers) | `xtask` |
| Built-in LLM providers | Model providers configured in Zed (API keys, subscriptions, gateways and local models), the LLM Providers settings page, the AI onboarding card, the `language_models` setting, and passing a Google AI key stored by Zed to Gemini CLI | `language_models`, `ai_onboarding`, `aws_http_client`, `bedrock`, `deepseek`, `google_ai`, `llama_cpp`, `lmstudio`, `mistral`, `ollama`, `open_router`, `openai_subscribed`, `opencode`, `x_ai`, `x_ai_subscribed` |
| Copilot Chat | Copilot Chat as a model provider and its sign-in mode. Copilot sign-in for edit predictions stays | `copilot_chat`, `anthropic` |
| Other edit prediction providers | Codestral, Mercury and the OpenAI-compatible provider, with their settings, API keys, prompt formats, the edit history and context they sent, and the edit prediction context view | `codestral`, `open_ai`, `zeta_prompt`, `edit_prediction_context` |
| AI commit messages | Commit message generation in the git panel and the commit modal, the `git::GenerateCommitMessage` action and its keybindings, and the `commit_message_model`, `commit_message_instructions` and `commit_message_include_project_rules` settings | None |
| Inline assistant | The editor and terminal inline assistant, its prompt templates and prompt overrides folder, its actions and keybindings, its buttons in the quick action bar, terminal panel and diagnostics toolbar, and the `inline_assistant_model`, `inline_assistant_use_streaming_tools` and `inline_alternatives` settings | None |
| Vim and Helix | Vim and Helix modes, the Vim keymap and the `vim` action namespace, the `vim_mode`, `helix_mode` and `vim` settings and their settings pages, the toggles in onboarding, the quick action bar and the extensions page, and the status bar mode indicator. The Vim marks tables stay in the database, unused | `vim`, `vim_mode_setting` |
| Base keymaps | The VS Code, JetBrains, Sublime Text, Atom, TextMate, Emacs, Cursor and None base keymaps, the `base_keymap` setting, and its pickers in onboarding, the settings editor and the `zed::ToggleBaseKeymapSelector` action. The Zed keymap is always the base | None |
| Docs site | The mdBook site build: its config, theme and redirects, the docs preprocessor with its keybinding and action templates and the generated All Actions page, the action-metadata script and the hidden `--dump-all-actions` flag. The docs are read on GitHub | `docs_preprocessor` |
| Crates that don't ship | The eval CLI and LLM unit evals (with their `unit-eval` features, fixtures and run script), the extension CLI, the settings schema generator, the theme importer and its script, the benchmark crates and the agent model search script, the web and iOS GPUI backends, and upstream's GLSL, HTML and Proto extension sources with their extraction runbook. Those extensions still install from the extension store | `eval_cli`, `eval_utils`, `extension_cli`, `schema_generator`, `theme_importer`, `benchmarks`, `agent_ui_benchmarks`, `editor_benchmarks`, `fs_benchmarks`, `project_benchmarks`, `worktree_benchmarks`, `gpui_web`, `gpui_ios`, `zed_glsl`, `zed_html`, `zed_proto` |
| Backward compatibility | Settings and keymap migrations with the "Backup and Update" banner, deprecated action aliases (such as `editor::CopyPath` or `assistant::ToggleFocus`), old names of settings values (such as `"restore_on_startup": "none"` or `"soft_wrap": "preferred_line_length"`), and the deprecated `agent.sidebar_side`, `agent.threads_sidebar_default_width` and `agent.threads_sidebar_auto_open` settings | `migrator` |
| Legacy data readers | Code that read data only older versions wrote: the Rules-to-Skills migration with its `agent::RerunRulesToSkillsMigration` action and toast, the prompt library database behind it and its v1 upgrade, Rule mentions in Threads, the one-time sidebar Thread backfills, the old single agent panel key, panel sizes stored in the old panel keys, the `device_id` key upgrade (with the installation ID nothing read), the regrouping of Delta checkouts saved by older builds, the one-time rewrites of the settings file for the editor panel layout and for uninstalled agent extensions, the macOS and Linux cleanup of installer folders that older versions left in the temp folder, the exception for a Nightly-only workspace database step, old names in saved agent panel, sidebar and multi-workspace data and in tasks (`create_git_worktree`), and the old agent form of `agent::NewExternalAgentThread`. Database migration steps are unchanged | `prompt_store` |
| Dead telemetry code | The remote OS-version probe on SSH, WSL and Docker connections, GPUI's unused hang monitor (Zed's own hang detection stays), crash tags and the Sentry user ID, the screen-capture build feature and rodio's recording and WAV output features. Proto messages, fields and error codes that only collaboration, crash upload or telemetry used are gone, with their numbers reserved | None |
| Collaboration and onboarding leftovers | The facepile, the avatar audio and availability indicators and the Collaboration component scope, unused icons, the title bar onboarding banner with its `title_bar.show_onboarding_banner` setting and the `workspace::RestoreBanner` and `agent::ResetOnboarding` actions, the `prevent_sharing_in_public_channels` setting, and keybindings for contexts nothing sets | None |
| Zed Agent | Zed's own agent and everything only it used: profiles and the tool picker, the Tool Permissions and Sandbox settings pages, the per-thread sandbox toggle, title regeneration, "new Thread from summary", copying and loading Threads through the clipboard, Thread mentions and their completions, skill completions and the Skills entry of the add-context menu, the permission dropdown with its command patterns, steering with a queued message, the terminal mode without a PTY, the native Thread host in Paired Devices, the global `AGENTS.md` instructions, the system prompt templates, the project snapshot recorded for telemetry, their actions and keybindings, and the `default_model`, `subagent_model`, `thread_summary_model`, `compaction_model`, `favorite_models`, `model_parameters`, `default_profile`, `profiles`, `auto_compact`, `auto_generate_thread_titles`, `tool_permissions`, `sandbox_permissions` and `terminal_output_limit_bytes` agent settings. The Skills page now lists skills on its own. Zed Agent Threads saved in the database are hidden | `agent`, `eval_cli` |
| Model crates | The built-in model stack: the model registry, provider and request types, the API key and credentials helpers with their read gate, the model picker for Zed's models and the agent panel's other model picker that only it fed (agents pick models through their configuration options), the `model` option Paired Devices built from it, provider error callouts (rate limits, missing credentials and similar) in Threads, and icons nothing shows. Image mentions are still encoded in the agent panel | `language_model`, `language_model_core`, `language_model_selector` |
| Terminal sandboxing | The OS sandbox Zed Agent ran its terminal commands in (Seatbelt, Bubblewrap and the Windows sandbox) with its network proxy, the sandbox launcher entry points in the app and the CLI, and the sandbox approval prompts and warnings in Threads. Terminals that agents create were never sandboxed and run as before | `sandbox`, `sandbox_linux`, `http_proxy` |
| Upstream docs pages | Upstream's doc-writing conventions and example pages, the guides for migrating from other editors, the pages on publishing to Zed's extension registry, the AI feedback and training data page, and pages nothing linked to any more (quick start, default key bindings, text threads, slash commands) | None |

Edit prediction works with GitHub Copilot only (`edit_predictions.provider` is `copilot` or `none`).

MCP servers that use OAuth register through Dynamic Client Registration, or a `client_id` pre-registered in settings. Upstream Zed also identifies itself with a client metadata document hosted on zed.dev; the fork doesn't, so authorization servers that support only that method need a pre-registered `client_id`.

### Still using zed.dev

The extension store browses, installs and updates extensions through Zed's extension API on zed.dev (`extension_host`, with the URL taken from the `server_url` setting), so the fork stays compatible with Zed's extensions and themes ([ADR 0009](../../adr/0009-support-every-zed-extension.md)). `cloud_api_types` keeps only the extension API types for this.

## Added

- **Help links point at this repository.** Links in the app open pages under `docs/src` on GitHub, built by `release_channel::docs_url`.
- **Updates from this fork's GitHub releases.** `auto_update` downloads and installs the newest release that has the current platform's installer. Releases are tagged `v<version>-g<7-character commit>`, and a release counts as newer when it was built from a different commit. Set `ZED_RELEASES_REPOSITORY` at build time to point a build at a different repository.
- **Claude Code usage in the status bar** (`claude_usage` crate). It reads Claude Code's own OAuth credentials and shows the 5-hour and weekly limits. It never refreshes the token itself. Turn it off with `status_bar.claude_usage_button`.
- **Claude Agent threads continue after a usage limit resets** (`agent.continue_after_usage_limit`). Claude Code does this only in its interactive terminal app, not for Zed. For a local thread the thread view waits for the reset; a remote thread's Host does it. Both send Claude Code's own continue message and find the reset time the same way, through the `claude_limits` crate. See [Usage Limits](../ai/external-agents.md#claude-usage-limits).
- **Remote agent threads run in a Host** (`host` crate, `remote_server host` and `remote_server attach`). One headless process per remote user and release channel runs the agents and keeps threads going while Zed is Detached: it holds permission prompts, the message queue and the threads' records, and lists the threads for the sidebar ([ADR 0012](../../adr/0012-one-headless-host-per-computer.md)). See [Agent Threads on the Remote](../remote-development.md#agent-threads-on-the-remote).
- **New Threads start with the agent used last.** Without one they use the first agent in `agent_servers`, by ID, and without any agent the agent registry opens. A Paired Device that starts a Thread without naming an agent gets the same agent.
- **Paired Devices** (`paired_devices` crate). A phone running the mobile app pairs with Zed by scanning a QR code, then connects over the user's Tailscale tailnet and speaks ACP with Zed as the agent. Zed listens only on its tailnet address. See [Paired Devices](../ai/paired-devices.md) and the [Paired Devices API](./paired-devices-api.md).
- **GitHub pull requests** (`github` crate). The git panel shows a badge with the checked-out branch's pull request, and sidebar Thread rows and the Thread view header show each Thread's Linked Pull Requests, found through GitHub's API from Zed on this computer with a token saved in the keychain (`github: Sign In`), an environment variable or `gh`. A Thread's pull request can also be linked or unlinked by hand, and a Thread can Watch a pull request so new review comments are sent to its agent automatically. See [GitHub Pull Requests](../github-pull-requests.md).
- **Release workflows**: `fork_release`, `release_linux`, `release_macos` and `release_windows` in `.github/workflows`, all started by hand. [Publishing a release](https://github.com/erykhad/the-zed#publishing-a-release) in the README describes them.

## Building and checking

The toolchain is pinned in `rust-toolchain.toml`. Platform setup is in [macOS](./macos.md), [Linux](./linux.md) and [Windows](./windows.md).

The workspace has over 200 crates. Build and check only the crates you change:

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

- `.config/typos.toml`: excluded paths.
- `assets/keymaps/*.json` and `assets/settings/default.json`: action names and settings keys.
- `docs/src`: links and action names, and the pages and anchors that help links in the app name (`release_channel::docs_url`).

The release asset names are a contract between `script/bundle-*`, `.github/workflows/release_*.yml` and `auto_update` (`app_asset_name` and `release_asset_name`). The tests `test_app_asset_names_match_release_workflows` and `test_release_asset_names_match_bundle_scripts` cover them, so update all three places together.

## Settings and data are shared with Zed

The fork uses the same settings and data folders as upstream Zed (`~/.config/zed` on macOS and Linux), so it opens existing settings, keymaps, Threads and databases. Settings and keymap migrations aren't kept: settings, keymaps and saved data are read only in their current format, and keys of removed features, such as `vim_mode`, are ignored. Database migration steps stay and are append-only, so an existing database keeps opening. The app doesn't delete leftover files in these folders. See [ADR 0004](../../adr/0004-no-backward-compatibility.md).

Don't point upstream Zed at the same folders. Its database migration steps can stop the fork's database from opening, and its settings migrations can rename keys to names the fork doesn't know.

## Taking changes from upstream

Upstream fixes are cherry-picked onto a branch and merged in one pull request, as in [#7](https://github.com/erykhad/the-zed/pull/7). Picks leave out upstream's migrations, compatibility shims and changes that depend on removed code, such as `client::telemetry` or `feature_flags`. To keep picks applying cleanly, the fork deletes whole files freely and keeps edits to files upstream also changes small. See [ADR 0005](../../adr/0005-upstream-changes-arrive-by-cherry-pick.md).
