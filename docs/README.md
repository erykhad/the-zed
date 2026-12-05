# Zed Docs

The docs are markdown files under [`src`](./src), read on GitHub. There is no docs site and no build step ([ADR 0006](./adr/0006-docs-are-read-on-github.md)). [https://zed.dev/docs](https://zed.dev/docs) serves upstream Zed's docs, which still describe products this fork removed.

## Reading

Start at [`src/SUMMARY.md`](./src/SUMMARY.md), the table of contents. GitHub renders each page, and relative links between pages work.

The app's help links open the same pages on GitHub, on the `main` branch (`release_channel::docs_url`).

Pages taken from upstream still contain syntax meant for upstream's site, which GitHub shows as raw text:

- `{#kb scope::Action}` is the keybinding for an action. Look it up in the keymap editor or in `assets/keymaps`.
- `{#action scope::Action}` is an action. Search for it in the command palette, where `editor::GoToDefinition` shows as `editor: go to definition`.
- `{#some-id}` after a heading, and front matter between `---` lines at the top of a page, were for the site only.

## Editing

Edit the markdown directly, in your editor or on GitHub, and check the result in GitHub's preview or Zed's markdown preview.

- Write new text in plain GitHub markdown, without the syntax above. [`AGENTS.md`](./AGENTS.md) has the conventions for keybindings, actions, section links and the rest.
- Add new pages to `src/SUMMARY.md`, and remove deleted ones.
- Before renaming a page or changing a heading, search `crates/` for help links to its path and anchor.
- Host images and videos outside the repository, for example on GitHub's asset storage, and link to them. Binary files in Git bloat the repository.
- Format with Prettier before committing: `cd docs && npx prettier --write src/`.
