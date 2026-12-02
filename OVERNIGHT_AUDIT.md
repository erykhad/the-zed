# Overnight audit: 2026-12-02

This is an unattended audit of the fork against upstream Zed, run as one batch job. Every change is in a draft PR for review; nothing was merged.

> **Read this first:** none of the code changes were compiled. The job ran in a cloud sandbox with no network access to crates.io and only 2 CPU cores and 7 GB of RAM, so `cargo check`, `./script/clippy` and `cargo test` could not run. Everything was checked statically instead (manifest parsing, lockfile consistency, `rustfmt`, and reference searches). Each PR lists the exact scoped commands to run before merging.

## Pull requests

| PR | Branch | Concern | Size |
| --- | --- | --- | --- |
| [#8](https://github.com/erykhad/the-zed/pull/8) | `audit/fork-cleanup` | Audit: bugs and dead references | 3 files, +27 / −34 lines, 1 bug fix |
| [#9](https://github.com/erykhad/the-zed/pull/9) | `cleanup/remove-legacy` | Remove unused code and dependencies | 16 files, −725 lines |
| [#10](https://github.com/erykhad/the-zed/pull/10) | `refactor/simplify` | Simplify redundant logic | 4 files, +14 / −55 lines |
| [#11](https://github.com/erykhad/the-zed/pull/11) | `docs/agent-ready` | Docs and agent rules | 8 files: README, AGENTS.md, CLAUDE.md, 5 docs pages |
| this PR | `report/overnight-audit` | This report | 1 file |

A test merge of #8, #9 and #10 onto `main` completes without conflicts. #8 and #10 both edit `crates/auto_update/src/auto_update.rs`, but in separate hunks. #11 only touches docs. Any merge order works.

## Scope and method

- **Baseline:** merge base with `zed-industries/zed` `main` is `72bad71c41`. Since then `main` has 87 non-merge commits: 26 are the fork's own, and 61 are upstream cherry-picks (merged in #7). Only the fork's own 26 commits were audited.
- **Size:** the diff from the merge base to `main` (cherry-picks included) is 1,148 files, +16.9k / −209.8k lines. The fork's own commits deleted 18 crates and touched 78 crates that still exist.
- **Static checks used, since Cargo couldn't build:**
  - `cargo metadata --offline --no-deps` to parse every workspace manifest. This needs the installed stable toolchain, because the pinned 1.100.0 toolchain couldn't be downloaded.
  - A script comparing every workspace package's dependency list in `Cargo.lock` with its manifest.
  - A cargo-machete-style scan of unused dependencies in the 78 touched crates, keeping only dependencies that became unused after the merge base.
  - Searches for the 18 deleted crate names, the 82 actions that disappeared, and `default.json` keys missing from `settings_content`.
  - A check of package names in `corgi.toml` against the workspace and lockfile, and of paths in `typos.toml` against the tree.
  - Public items with exactly one occurrence at `HEAD` but more than one at the merge base, meaning their callers were deleted.
  - Init functions whose only callers were in deleted crates. This bug class caused the missing title bar fixed in a04f593.
  - `rustfmt --edition 2024` on every edited `.rs` file, and `prettier` on the edited docs.
- **Read by hand:** the fork updater (`auto_update`, about 1,200 lines from 7f8dee3), the `claude_usage` crate (990 lines), the title-bar re-initialization (a04f593), the feature-flag and sandbox-toggle commit (877de37) at diff level, and the leftover account and terminal paths.

## What changed

### #8: Audit fixes
- **Bug (`auto_update`):** when no version was requested, the remote-server download used the newest release with *any* assets. Each platform's workflow publishes on its own, so that release could lack the needed `zed-remote-server-<os>-<arch>` file. It now uses `newest_release_with_asset`, which the app-update path already uses.
- `corgi.toml`: removed the `[extra-inputs]` entry for the deleted `edit_prediction_cli`.
- `.config/typos.toml`: removed 3 excluded paths in deleted crates.

### #9: Legacy and unused code
- Unused dependencies: `edit_prediction_ui` (`buffer_diff`, `markdown`, `theme_settings`), `zed` (`time_format`), `open_ai` (`rand`), and the `clock` test-support dev-dependency in `auto_update`, `language_models`, `remote_server` and `sidebar`. `Cargo.lock` was edited by hand: only 9 dependency edges were removed, with no version changes.
- Dead modules: `open_ai::batches` and `anthropic::batches` (532 lines). Their only user was `edit_prediction_cli`.
- Dead items: 5 `zeta_prompt::udiff` helpers and constants, `client::zed_urls::edit_prediction_docs`, and `settings_content::PanelSettingsContent`.
- `corgi.toml`: removed the GLib `PKG_CONFIG` entries and two Debian GLib packages, which only `libwebrtc` (calls) needed.

### #10: Simplification
- `Project::supports_terminal` was always true once collab projects were gone. Removed it, along with the terminal panel's unreachable "not yet supported for remote/collaborative projects" errors and guards, and the agent panel's use of it.
- `auto_update`: two remote-server functions repeated `AutoUpdater::get`; they now call it.

### #11: Docs and agent rules
- New `docs/src/development/fork.md` covering removed and added features, scoped commands, files the compiler doesn't check, and why migrations stay. Linked from the README, `SUMMARY.md` and `development.md`.
- `AGENTS.md`: 5 fork rules. `CLAUDE.md`: imports `AGENTS.md`.
- README: drops "multiplayer" and describes the fork. The development docs no longer claim release debug symbols are in Sentry.

## Checked and found clean
- No `use`, path or manifest references to the 18 deleted crates remain, except in an eval fixture copy of an old `zed.rs`, which isn't compiled.
- None of the 82 removed actions is referenced in keymaps, settings or docs.
- Every key in `assets/settings/default.json` exists in `settings_content`.
- `Cargo.lock` matches the workspace: no stale local packages and no missing edges.
- No `[workspace.dependencies]` entry is unused.
- No crate `init` was left without a caller. `notifications::init` no longer exists, so it needs no caller.
- `docs/src` has no broken relative links.
- `claude_usage`: careful about tokens (no `Debug` impl, parse errors aren't logged because they could quote values from the file, no token refresh), and stops polling when hidden. No defects found.
- Short SHAs are 7 characters everywhere: in the workflows, in `AppCommitSha::short` and in the tag parser.

## Skipped, and why
- **All compilation, clippy and tests:** no registry access, and not enough cores or RAM. Every PR lists scoped commands to run.
- **Removing the zed.dev account sign-in:** see follow-up 1. It touches about 10 crates, and deleting that much code without a compiler would be reckless.
- **Removing `migrator` settings migrations and `prompt_store`'s rules-to-skills migration:** these are not dead. The fork reads the same `~/.config/zed` as upstream Zed.
- **Orphaned helpers in upstream core crates** (listed below): left in place to keep upstream rebases cheap, as `AGENTS.md` asks.
- **Reviewing the 61 upstream cherry-picks:** out of scope (not fork changes).
- **mdBook build:** needs the workspace to compile.

## Recommended follow-up PRs
1. **Remove the zed.dev account.** `client::Client::sign_in`, `authenticate_with_browser`, `cloud_api_client`, `cloud_api_types`, the `UserStore` current-user fetch, the title bar's **Sign In** button and avatar menu, `onboarding`'s `SignIn` action, `authenticate()` at startup in `zed/src/main.rs`, the `title_bar.show_sign_in` and `show_user_picture` settings, and `ClientSettings::server_url`. Today signing in only fetches an avatar. Needs a machine that can compile.
2. **Add a minimal CI workflow** that runs `./script/clippy -p` and `cargo test -p` for the crates changed in a PR. Right now nothing checks PRs, which is how the missing title bar (a04f593) and the clippy errors (dc6733d) reached `main`.
3. **Run `./script/clippy` across the whole workspace once** on a capable machine (including cargo-shear and typos) to catch anything this static pass missed, especially warnings in crates the fork touched but this audit only searched.
4. **Merge `Project::is_via_remote_server()` and `is_remote()`**, which are now the same check (15 call sites). This is optional, because it adds upstream conflicts.
5. **Drop the unused `_cx` parameter** of `AgentPanel::should_create_terminal_for_new_entry` (10 call sites) after #10 lands.
6. **Look at `zeta_prompt`.** Most of its prompt formats served cloud Zeta. A compile-guided prune could remove much more than the helpers taken out in #9.
7. **Delete the orphaned helpers below** if you decide upstream rebase cost doesn't matter for them.

## Orphaned helpers kept on purpose

These are public items with no remaining callers. Each lost its last callers when the fork deleted `collab` (including its integration tests), `channel`, `edit_prediction_cli` or the cloud edit-prediction code. They live in upstream-maintained crates. The names come from a text search, so check each one before deleting it.

| Item | Defined at |
| --- | --- |
| `FRAME_DURATION_BUCKETS_MS` | `crates/gpui/src/profiler.rs:1003` |
| `anchor_to_offset_in_result` | `crates/language/src/buffer.rs:937` |
| `as_unified_diff` | `crates/language/src/buffer.rs:794` |
| `build_result_buffer` | `crates/language/src/buffer.rs:917` |
| `clear_globals` | `crates/gpui/src/app.rs:2836` |
| `commit_history_shas` | `crates/git_ui/src/git_panel.rs:9907` |
| `deferred_ops_len` | `crates/text/src/text.rs:855` |
| `disable_worktree_scanner` | `crates/project/src/project.rs:2445` |
| `document_links_for_buffer` | `crates/project/src/lsp_store/document_links.rs:268` |
| `enable_tcp_proxy` | `crates/remote/src/transport/mock.rs:124` |
| `explicit_title` | `crates/multi_buffer/src/multi_buffer.rs:2250` |
| `force_backtrace` | `crates/crashes/src/crashes.rs:31` |
| `forget_code_lens_task` | `crates/project/src/lsp_store/code_lens.rs:499` |
| `get_git_committer` | `crates/git/src/repository.rs:1342` |
| `has_open_buffer` | `crates/project/src/project.rs:1914` |
| `has_update_observer` | `crates/worktree/src/worktree.rs:932` |
| `index_matches_head_for_buffer` | `crates/project/src/git_store.rs:2236` |
| `initial_commit_data_for_test` | `crates/git_ui/src/git_graph.rs:5310` |
| `is_signed_out` | `crates/client/src/client.rs:179` |
| `language_servers_for_local_buffer` | `crates/project/src/lsp_store.rs:9989` |
| `load_asset_cached` | `crates/settings/src/keymap_file.rs:225` |
| `loaded_commit_data_for_test` | `crates/project/src/git_store.rs:11825` |
| `on_request_ext` | `crates/dap/src/client.rs:221` |
| `open_buffer_by_id` | `crates/project/src/project.rs:2723` |
| `panel_size_state` | `crates/workspace/src/workspace.rs:2583` |
| `query_name_and_write_permissions` | `crates/proto/src/proto.rs:936` |
| `register_fake_available_lsp_adapter` | `crates/language/src/language_registry.rs:413` |
| `release_query_param` | `crates/release_channel/src/lib.rs:238` |
| `remove_peer` | `crates/language/src/buffer.rs:3309` |
| `remove_worktree_for_repo` | `crates/fs/src/fs.rs:2634` |
| `request_sign_out` | `crates/client/src/client.rs:661` |
| `result_syntax_snapshot` | `crates/language/src/buffer.rs:933` |
| `result_text_snapshot` | `crates/language/src/buffer.rs:929` |
| `sandboxing_enabled` | `crates/agent/src/thread.rs:1960` |
| `set_name` | `crates/gpui/src/app/test_context.rs:762` |
| `set_unmerged_paths_for_repo` | `crates/fs/src/fs.rs:2681` |
| `stop_observing_updates` | `crates/worktree/src/worktree.rs:909` |
| `with_down` | `crates/edit_prediction_types/src/edit_prediction_types.rs:60` |
| `with_up` | `crates/edit_prediction_types/src/edit_prediction_types.rs:55` |

---

Generated by Claude Code. Session: https://claude.ai/code/session_01RX4Cr46CZ7wN86dAF9fXie
