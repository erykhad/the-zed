# No backward compatibility

The fork has one user, its owner, whose settings and data are already in the current format. So the app reads settings, keymaps and saved data only in their current format: there are no settings or keymap migrations, no readers for old data formats, and no deprecated action or setting aliases. Upstream keeps that code for its users updating from older versions; here it only costs build and reading time. Keys of removed features, such as `vim_mode` or `language_models`, are ignored when settings load, and the settings schema flags them in the editor.

Three rules protect the data that exists:

- **The settings and data folders stay shared with upstream Zed.**
- **Database migration steps are append-only.** New steps go at the end. Existing steps are never edited, reordered or removed, because the database stores every step it has applied and won't open when a stored step differs from the app's (`Connection::migrate` in `sqlez`). Tables that only removed features used, such as the Vim marks tables, stay as they are.
- **The app never deletes leftover files in the shared folders,** such as files of removed features, of older versions or of upstream Zed. A deletion can't be undone, and upstream Zed may still own the file. Files that a current feature manages, such as an uninstalled extension or an outdated language server download, are still cleaned up by that feature.

## Considered Options

- **Keeping settings and data migrations, so that anyone switching from upstream Zed keeps their setup.** This was the rule before. Rejected because nobody switches from upstream, and the code it kept is large: the `migrator` crate, deprecated aliases, and readers for formats that nothing current writes.
- **Giving the fork its own settings and data folders.** Rejected because it would in effect be a rebrand, and the owner's data would have to move.
- **Squashing the database migrations.** Rejected because the owner's database has already applied them.

## Consequences

- Compatibility with things outside the fork isn't backward compatibility, and stays: every extension API version and the old extension manifest format ([ADR 0009](./0009-support-every-zed-extension.md)), the deprecated theme color names that store themes use, ACP v1, older remote servers, a **Host** of another version than the Zed app or **Paired Device** **Attached** to it ([ADR 0012](./0012-one-headless-host-per-computer.md)), aliases for external API names, the macOS 12 and 13 and Windows 10 code paths, and `SoftWrap::PreferLine`, which the VS Code settings import still writes.
- Upstream Zed shouldn't be pointed at the same folders. It appends its own database migration steps, after which the fork's database may not open, and its settings migrations rename keys to names the fork doesn't know.
