# Upstream changes arrive by cherry-pick

The fork takes upstream changes by cherry-picking chosen commits onto a branch and merging that branch in one pull request, as in [#7](https://github.com/erykhad/the-zed/pull/7). It never merges or rebases onto upstream's main. A cherry-pick conflicts only where the fork changed the same code, so what a fork change costs depends on its shape:

- **Delete whole files, folders and crates freely.** A pick that touches a deleted file is resolved by dropping that part of it.
- **Edit files that upstream also changes only for large, self-contained wins.** Every such edit can conflict with later picks.
- **When picking, drop upstream's settings migrations and compatibility shims ([ADR 0004](./0004-no-backward-compatibility.md)) and its changes to removed features,** rather than bringing back what they depend on.

## Considered Options

- **Merging or rebasing onto upstream's main.** Rejected because it brings in every upstream change, including those to removed features, and every upstream change to code the fork deleted becomes a conflict.

## Consequences

- Some leftovers stay on purpose, because removing them would make picks conflict for little gain: the `telemetry_id` plumbing, the collaborator naming in agent following, collaboration comments and test strings, the first collaborator replica ID, and the call proto file name.
