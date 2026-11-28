---
title: Debugging Crashes
description: "Guide to debugging crashes for Zed development."
---

# Debugging Crashes

When Zed panics or crashes, a sidecar process writes a [minidump](https://chromium.googlesource.com/breakpad/breakpad/+/master/docs/getting_started_with_breakpad.md#the-minidump-file-format) and a JSON metadata file into the logs folder. On macOS that folder is `~/Library/Logs/Zed`. On Linux it is `$XDG_DATA_HOME/zed/logs` (or `~/.local/share/zed/logs`). On Windows it is the logs folder under Zed's data folder. The file names are the session id, with `.dmp` and `.json` extensions.

Zed does not upload those files.

These crash reports include useful data, but they are hard to read without spans or symbol information. You can still analyze them locally by downloading source and an unstripped binary (or separate symbols file) for your Zed release, then running:

```sh
zstd -d ~/.local/share/zed/<uuid>.dmp -o minidump.dmp
minidump-stackwalk minidump.dmp
```

Alongside the minidump in your logs directory, you should also see a `<uuid>.json` file with metadata such as the panic message, span, and system specs.

## Using a Debugger

If you can reproduce the crash consistently, use a debugger to inspect program state at the crash point.

For setup details, see [Using a debugger](./debuggers.md#debugging-panics-and-crashes).
