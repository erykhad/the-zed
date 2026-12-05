# No Vim or Helix, and only the Zed base keymap

The owner edits with Zed's own keymap, so Vim and Helix modes go (the `vim` crate, about 61k lines), and so do the alternative base keymaps: VS Code, JetBrains, Sublime Text, Atom, TextMate, Emacs, Cursor and `None`. Every base keymap is a bundled file that each action removal or rename has to keep in sync, and Vim mode reaches into the editor, onboarding, the status bar and settings. Editors that offered Vim-style modal editing, such as the message editor, the commit editor and notebooks, behave as normal editors. Settings that still contain `vim_mode` or `vim` load without errors, and those keys are ignored ([ADR 0004](./0004-no-backward-compatibility.md)).

## Consequences

- Kept, to limit conflicts with upstream picks ([ADR 0005](./0005-upstream-changes-arrive-by-cherry-pick.md)): the Vim keybinding source variant, because removing it renumbers keymap precedence; the `vim.*` theme colors; and the public helpers in shared crates that only Vim called.
- Vim-style modelines and the terminal's vi mode aren't Vim mode, and stay.
- The Vim marks tables stay in the database, unused ([ADR 0004](./0004-no-backward-compatibility.md)).
