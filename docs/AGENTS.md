# Zed Documentation Guidelines

The docs are read on GitHub, as rendered markdown under `docs/src`. There is no docs site ([ADR 0006](./adr/0006-docs-are-read-on-github.md)).

## Writing for GitHub

Write new text in plain GitHub markdown, in every page. Pages the fork wrote or rewrote, such as `development/fork.md`, `development/paired-devices-api.md` and `ai/paired-devices.md`, are plain GitHub markdown throughout. Upstream's pages still contain mdBook syntax, which GitHub shows as raw text. Leave it in lines you don't otherwise change.

New text uses plain markdown for these, and no `{#kb ...}`, `{#action ...}` or `{#anchor}` syntax:

- **Keybindings**: the keys in backticks, macOS first: `Cmd+Shift+P` (macOS) or `Ctrl+Shift+P` (Linux/Windows). Join keys pressed together with `+`, and separate a sequence with a space: `Cmd+K Cmd+C`.
- **Actions**: the name the command palette shows, in backticks: `command palette: toggle`.
- **Section links**: a plain heading, linked by the anchor GitHub derives from its text (lowercased, spaces as hyphens, punctuation dropped): `[inotify errors](./linux.md#could-not-start-inotify)`.
- **Page titles**: the H1 heading, with no front matter.
- **Code blocks**: the language tag alone, such as `json` or `sh`.

## Links and files

- Link relatively: `[Agent Panel](./agent-panel.md)`, `[Telemetry](../telemetry.md)`.
- The app's help links name a page path and anchor, such as `release_channel::docs_url("linux#could-not-start-inotify")`. Renaming or moving a page, or changing a heading, can break them: search `crates/` and `docs/` for the old path and anchor.
- `docs/src/SUMMARY.md` is the table of contents. Add new pages there and remove deleted ones. Nest with 2 spaces per level.
- Images and videos are hosted outside the repository, such as on zed.dev or in GitHub's asset storage. Link to them.
- Format with Prettier before committing: `cd docs && npx prettier --write src/` (config in `docs/.prettierrc`).

## Voice and Tone

### Core Principles

- **Practical over promotional**: Focus on what users can do, not on selling Zed. Avoid marketing language like "powerful," "revolutionary," or "best-in-class."
- **Honest about limitations**: When Zed lacks a feature or doesn't match another tool's depth, say so directly. Pair limitations with workarounds or alternative workflows.
- **Direct and concise**: Use short sentences. Get to the point. Developers are scanning, not reading novels.
- **Second person**: Address the reader as "you." Avoid "the user" or "one."
- **Present tense**: "Zed opens the file" not "Zed will open the file."

### What to Avoid

- Superlatives without substance ("incredibly fast," "seamlessly integrated")
- Hedging language ("simply," "just," "easily")—if something is simple, the instructions will show it
- Apologetic tone for missing features—state the limitation and move on
- Comparisons that disparage other tools—be factual, not competitive
- Meta-commentary about honesty ("the honest take is...", "to be frank...", "honestly...")—let honesty show through frank assessments, not announcements
- LLM-isms and filler words ("entirely," "certainly,", "deeply," "definitely," "actually")—these add nothing
- Heavy use of em or en dashes

## Content Structure

### Page Organization

1. **Start with the goal**: Open with what the reader will accomplish, not background
2. **Front-load the action**: Put the most common task first, edge cases later
3. **Use headers liberally**: Readers scan; headers help them find what they need
4. **End with "what's next"**: Link to related docs or logical next steps

### Standard Page Layout

1. **Title** (H1) - Single sentence or phrase
2. **Overview/Introduction** - 1-3 paragraphs explaining what this is
3. **Getting Started** - Prerequisites and first steps
4. **Main Content** - Feature details, organized by topic
5. **Advanced/Configuration** - Power user options
6. **See Also** (optional) - Related documentation links

### Section Patterns

For how-to content:

1. Brief context (1-2 sentences max)
2. Steps or instructions
3. Example (code block or screenshot reference)
4. Tips or gotchas (if any)

For reference content:

1. What it is (definition)
2. How to access/configure it
3. Options/parameters table
4. Examples

## Formatting Conventions

### Code and Settings

- Inline code for setting names, file paths, commands: `format_on_save`, `.zed/settings.json`, `zed .`
- Code blocks for JSON config, multi-line commands, or file contents
- Always show complete, working examples—not fragments

### Terminal Commands

Use `sh` code blocks for terminal commands, not plain backticks:

```sh
brew install --cask zed
```

Not:

```
brew install --cask zed
```

For single inline commands in prose, backticks are fine: `zed .`

### Tables

Use tables for:

- Keybinding comparisons between editors
- Settings mappings (e.g., VS Code → Zed)
- Feature comparisons with clear columns

Format:

```
| Action | Shortcut | Notes |
| --- | --- | --- |
| Open File | `Cmd+O` | Works from any context |
```

### Callouts

Use blockquotes with a bold label:

```markdown
> **Note:** Important information the user should know.

> **Tip:** Helpful advice that saves time or improves workflow.

> **Warn:** Caution about potential issues or gotchas.
```

Reserve tips for genuinely useful information, not padding.

## Writing Guidelines

### Settings Documentation

- **Settings Editor first**: Show how to find and change settings in the UI before showing JSON
- **JSON as secondary**: Present JSON examples as "Or add this to your settings.json" for users who prefer direct editing
- **Complete examples**: Include the full JSON structure, not just the value:

```json
{
  "languages": {
    "Python": {
      "tab_size": 4
    }
  }
}
```

### Migration Guides

- **Jobs to be done**: Frame around tasks ("How do I search files?") not features ("File Search Feature")
- **Acknowledge the source**: Respect that users have muscle memory and preferences from their previous editor
- **Keybindings tables**: Essential for migration docs—show what maps, what's different, what's missing
- **Trade-offs section**: Be explicit about what the user gains and loses in the switch

### Feature Documentation

- **Start with the default**: Document the out-of-box experience first
- **Configuration options**: Group related settings together
- **Cross-link generously**: Link to related features, settings reference, and relevant guides

## Terminology

| Use             | Instead of                                                            |
| --------------- | --------------------------------------------------------------------- |
| folder          | directory (in user-facing text)                                       |
| project         | workspace (Zed doesn't have workspaces)                               |
| Settings Editor | settings UI, preferences                                              |
| command palette | command bar, action search                                            |
| language server | LSP (spell out first use, then LSP is fine)                           |
| panel           | tool window, sidebar (be specific: "Project Panel," "Terminal Panel") |

## File Locations

- Settings: `~/.config/zed/settings.json` on macOS and Linux, `%AppData%\Zed\settings.json` on Windows
- Keymap: `~/.config/zed/keymap.json` on macOS and Linux, `%AppData%\Zed\keymap.json` on Windows

## Examples

### Good: Direct and actionable

```
To format on save, open the Settings Editor (`Cmd+,`) and search for `format_on_save`. Set it to `on`.

Or add this to your settings.json:
{
  "format_on_save": "on"
}
```

### Bad: Wordy and promotional

```
Zed provides a powerful and seamless formatting experience. Simply navigate to the settings and you'll find the format_on_save option which enables Zed's incredible auto-formatting capabilities.
```

### Good: Honest about limitations

```
Zed doesn't index your project like IntelliJ does. You open a folder and start working immediately—no waiting. The trade-off: cross-project analysis relies on language servers, which may not go as deep.

**How to adapt:**
- Use `Cmd+Shift+F` for project-wide text search
- Use `Cmd+O` for symbol search (powered by your language server)
```

### Bad: Defensive or dismissive

```
While some users might miss indexing, Zed's approach is actually better because it's faster.
```

## Safety Constraints

### Must Not

- Remove sections documenting existing functionality
- Change URLs or anchor links without verifying references
- Modify `SUMMARY.md` structure without corresponding content
- Add speculative documentation for unreleased features
- Include internal implementation details not relevant to users

### Must

- Preserve existing structure when updating content
- Document settings and actions under their current names only ([ADR 0004](./adr/0004-no-backward-compatibility.md))
- Flag uncertainty explicitly rather than guessing
- Link to related documentation when adding new sections

## Change Classification

### Requires Documentation Update

- New user-facing features or commands
- Changed keybindings or default behaviors
- Modified settings schema or options
- Deprecated or removed functionality
- API changes affecting extensions

### Does Not Require Documentation Update

- Internal refactoring without behavioral changes
- Performance optimizations (unless user-visible)
- Bug fixes that restore documented behavior
- Test changes
- CI/CD changes

## Behavioral Guidelines

### Conservative by Default

- When uncertain whether to document something, flag it for human review
- Prefer smaller, focused updates over broad rewrites
- Do not "improve" documentation unrelated to the triggering code change

### Incremental Updates

- Update existing sections rather than creating parallel documentation
- Maintain consistency with surrounding content
- Follow the established patterns in each documentation area
