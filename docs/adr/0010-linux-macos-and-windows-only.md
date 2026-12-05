# Linux, macOS and Windows only

The fork builds and releases for Linux, macOS and Windows, the platforms its release workflows cover. Platforms and packaging that no workflow builds go: FreeBSD, the web and iOS GPUI backends (`gpui_web` and `gpui_ios`), Nix, Flatpak and the Docker distro tests. Nothing here builds or tests them, so they break unnoticed: the Nix setup had already stopped evaluating. Minimum OS versions stay where upstream has them, so the macOS 12 and 13 and Windows 10 code paths stay.

## Consequences

- `cfg` branches for other targets inside files that upstream also changes, such as FreeBSD ones, can stay: removing them would make picks conflict for little gain ([ADR 0005](./0005-upstream-changes-arrive-by-cherry-pick.md)).
