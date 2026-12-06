# agent_skills

Loading, parsing and writing of [Agent Skills](https://agentskills.io/specification) — `SKILL.md` files that extend an agent with task-specific instructions, references, and bundled scripts. Zed doesn't run skills itself: it lists, creates, shares and deletes them on the Skills settings page, and External Agents that support Agent Skills load them from disk.

This document explains the design decisions that aren't obvious from reading the code.

## What the spec says

[The spec](https://agentskills.io/specification) defines:

- The `SKILL.md` file format, with required `name` and `description` frontmatter fields and a Markdown body.
- The directory layout: a skill is a directory containing `SKILL.md` plus optional `scripts/`, `references/`, `assets/`.
- A progressive-disclosure model: the model sees a small catalog of name + description for every skill, then loads the body of one when it decides to use it, then loads bundled resources only when those instructions reference them.
- A handful of optional frontmatter fields: `license`, `compatibility`, `metadata`, `allowed-tools` (experimental).

The spec deliberately leaves a lot unspecified — where skills live on disk, how they're surfaced to the user, how the catalog is wrapped, what activation looks like, how name collisions resolve. Most of the design decisions below are about choices the spec doesn't make for us, plus a few places where we deviate from the spec on purpose.

## Discovery

### Only `.agents/skills`

Two scopes:

- **Global**: `~/.agents/skills/` — applies to every project.
- **Project-local**: `<worktree>/.agents/skills/` — applies only to the current project.

The cross-tool-friendly `.agents/` location was the spec's recommended convention at the time we shipped, and we picked the one location and stuck with it. We do not also scan tool-specific directories that other agent tools sometimes use for their own native skills, even though doing so would let users share skills they've already authored for those tools without copying them over.

The reasoning is interop friction is finite. If a user wants their skills to work in multiple tools, the right answer is for those tools to converge on the spec's location. Scanning a half-dozen tool-specific paths makes our discovery surface unpredictable and biases us toward whichever tools happened to ship first. A user who wants their existing skills to load in this agent can move or symlink them.

### Flat scan: only immediate children of the skills root

Discovery looks at exactly one level. A skill is `<skills_root>/<skill-name>/SKILL.md`. We do not recurse — `<skills_root>/group/some-skill/SKILL.md` would not be found.

The spec is a little ambiguous here. The example structure in the spec is flat, but the practical-rules section mentions a "max depth of 4-6 levels" which implies some implementations recurse. Some tools we surveyed use globbing patterns that would support nested skills.

But across every real skill collection we looked at — from multiple shipping tools, plus our own dogfood skills — none actually use nesting. Authors put skills as direct children of the skills root. So recursion costs us:

- A nontrivial amount of code (depth limits, dir-count caps, async recursion via boxed futures).
- A hardcoded ignore list for `.git`, `node_modules`, `target`, etc., to avoid pathological scan times when the recursion ends up somewhere it shouldn't.
- A surprising failure mode when a skill's resource directory happens to contain a `SKILL.md` (e.g. a skill that documents how to write skills).

Going flat eliminates all of that. If a real user shows up wanting to organize their skills into grouping subdirectories, we'll add it back; until then, the simpler thing wins.

### No ancestor walk for monorepos

We do not walk up the directory tree from the working directory looking for additional `.agents/skills/` directories at intermediate paths. Some tools do this so a skill at `<repo>/packages/frontend/.agents/skills/` is discovered when working in a deeper subdirectory of `frontend`.

We considered this and decided against it. The use case is real (per-package skills in a monorepo), but the implementation is fiddly: which paths count as "ancestors"? Stop at the worktree root? At the git root? What if there isn't a git repo? For now, project-local skills live at the worktree root and that's it. If monorepo-per-package skills become a real ask, we'll revisit.

### No remote skill registry, no user-configured paths

We don't fetch skills from URLs, and we don't honor a settings entry for "also look in this other directory." Skills come from the two locations above and that's it.

The tradeoff: less flexibility for power users, more predictability for everyone else. A user who needs an extra location can symlink it into `~/.agents/skills/`.

### Live reload

Adding, removing, or editing a `SKILL.md` updates the `SkillIndex`, which the Skills page shows, without restarting. `skill_index.rs` watches the global skills directory and follows project-local `.agents/skills/` through the worktree change events. A remote project's global skills come from the remote server, which watches them and tells the project when they change.

## Frontmatter parsing

### Strict validation is a permanent design decision

`name` must match `[a-z0-9-]{1,64}` and `description` must be 1–1024 characters and non-empty. If either fails, we reject the skill outright with a load error that surfaces in the UI.

Some implementations are more lenient — they warn but load anyway, on the theory that interop is more important than rule enforcement. **We are not doing that, and we are not going to.** This is not a feature gap we're tracking; it's a deliberate, permanent posture. The reasons:

1. The validation rules in the spec are short, clear, and easy to follow. A skill that fails them is authored incorrectly, full stop. There is no "legitimately diverging" case worth accommodating.
2. Surfacing the error loud-and-early is the *correct* user experience for an authoring system. The user fixes the typo and moves on. Silently loading a skill whose actual `name` doesn't match the directory — or whose `description` is missing — produces a worse outcome: a model that calls a skill with one name when the file says another, or a catalog entry that's blank or truncated.
3. The interop argument cuts the wrong way. If we lenient-parse skills authored for tools that lenient-parse, we're encouraging skills that won't load cleanly on stricter tools (including this one when used by other people). The way to keep skills portable is to enforce the spec, not to paper over violations.

If you find yourself thinking "maybe we should loosen this check just for X," the answer is no. Send the user a clear error and let them fix the file.

The only field beyond the spec that we honor is `disable-model-invocation`. Unknown fields are silently ignored, which is the standard YAML behavior.

### One-skill-file-per-directory

We only look at `SKILL.md` directly under each skill directory. Anything else in the directory — `scripts/init.py`, `references/spec.md`, `assets/template.html` — is bundled resources, not a separate skill.

A consequence: if a skill author puts a `SKILL.md` somewhere weird like `outer-skill/references/SKILL.md`, the flat scan won't load it as a skill. That's fine; bundled-resource directories shouldn't have their own `SKILL.md`.

## Override semantics

`SkillSource::precedence` orders skills: project-local over global over built-in, as the spec recommends. Agents that load the files decide how they resolve name collisions.

## Project-local skills require worktree trust

The Skills page lists project-local skills (`<worktree>/.agents/skills/`) only from worktrees the user has marked trusted, using Zed's project-trust mechanism (`TrustedWorktrees::can_trust`). When the user trusts a worktree, the index reloads that project's skills. Global skills (under `~/.agents/skills/`) are under the user's own home directory and are listed unconditionally.

## Where to start reading

- `agent_skills.rs` — types, frontmatter parsing, discovery, writing skills to disk, share links.
- `skill_index.rs` — the `SkillIndex` the Skills page reads, and how it follows each open project.
- `remote_global_skills.rs` — global skills on a remote project's machine.
- `crates/remote_server/src/global_skills.rs` — the remote server's side of that.
