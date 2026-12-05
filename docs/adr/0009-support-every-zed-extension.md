# Support every Zed extension

The fork stays compatible with every extension in Zed's registry. It keeps every extension API version, the old extension manifest format, and the zed.dev extension registry, even though the registry is a Zed Industries service. Extensions are how the owner gets languages and themes, and each one is built against the API version that was current when it was published, so dropping an old version breaks every extension still on it. This is compatibility with code outside the fork, so [ADR 0004](./0004-no-backward-compatibility.md) doesn't apply to it.

## Considered Options

- **Keeping only the API version that the installed extensions use** (0.7.0, for all of the owner's extensions that contain code). Rejected because installing an extension built against any other version would then fail.
- **Dropping the registry along with Zed's other hosted services.** Rejected because there is no other source of Zed extensions.

## Consequences

- The deprecated theme color names stay, because store themes still use them.
- The test extension and the extension API crate stay, so that extension loading stays tested.
- Upstream's first-party extension sources (GLSL, HTML and Proto) are removed: the app installs those extensions from the registry like any other.
