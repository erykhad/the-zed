# Docs are read on GitHub

There is no docs site. The owner reads the docs as markdown under `docs/src` on GitHub, and the app's help links open the pages there (`release_channel::docs_url`). zed.dev/docs serves upstream's docs, which describe the products the fork removed, and nobody publishes the mdBook build of this tree. So the site build goes: the mdBook config and theme, the redirects, and the `docs_preprocessor` crate, which pulled a pinned mdBook dependency tree into workspace builds.

On GitHub, the site-only syntax shows up as raw text: `{#kb ...}`, `{#action ...}`, `{#id}` heading suffixes and front matter. So the fork's own pages use plain GitHub markdown, and new text everywhere avoids that syntax. Upstream's pages aren't converted wholesale, because that would make their upstream changes conflict ([ADR 0005](./0005-upstream-changes-arrive-by-cherry-pick.md)).

## Considered Options

- **Publishing the fork's own docs site,** for example on GitHub Pages. Rejected because its one reader already reads the docs on GitHub, and it would keep the mdBook build in the workspace.

## Consequences

- Images hosted on zed.dev and absolute links to zed.dev docs stay as they are.
