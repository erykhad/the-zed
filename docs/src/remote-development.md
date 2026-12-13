---
title: Remote Development in Zed - SSH Workflows
description: Use remote development in Zed to edit code over SSH with local UI performance, remote terminals, language servers, and tasks.
---

# Remote Development

Remote Development lets you edit code on a remote server while running Zed locally. The UI stays responsive because it runs on your machine, while language servers, tasks, and terminals run on the server.

For day-to-day workflows, pair remote development with [Tasks](./tasks.md),
[Terminal](./terminal.md), and [Debugger](./debugger.md).

## Overview

Remote development requires two computers, your local machine that runs the Zed UI and the remote server which runs a Zed headless server. The two communicate over SSH, so you will need to be able to SSH from your local machine into the remote server to use this feature.

![Architectural overview of Zed Remote Development](https://zed.dev/img/remote-development/diagram.png)

On your local machine, Zed runs its UI, talks to language models, uses Tree-sitter to parse and syntax-highlight code, and stores unsaved changes and recent projects. The source code, language servers, tasks, and the terminal all run on the remote server. [AI features](./ai/overview.md) work in remote sessions, including the Agent Panel. Agent threads run on the remote server too, and keep running when Zed disconnects. See [Agent Threads on the Remote](#agent-threads-on-the-remote).

## Setup

1. Install Zed. See [Installing Zed](./installation.md).
1. Use {#kb projects::OpenRemote} to open the "Remote Projects" dialog.
1. Click "Connect New Server" and enter the command you use to SSH into the server. See [Supported SSH options](#supported-ssh-options) for options you can pass.
1. Your local machine will attempt to connect to the remote server using the `ssh` binary on your path. Assuming the connection is successful, Zed will download the server on the remote host and start it.
1. Once the Zed server is running, you will be prompted to choose a path to open on the remote server.
   > **Note:** Zed does not currently handle opening very large directories (for example, `/` or `~` that may have >100,000 files) very well. We are working on improving this, but suggest in the meantime opening only specific projects, or subfolders of very large mono-repos.

For simple cases where you don't need any SSH arguments, you can run `zed ssh://[<user>@]<host>[:<port>]/<path>` to open a remote folder/file directly. The CLI also accepts the scp style `zed ssh://[<user>@]<host>:~/project` or `zed ssh://[<user>@]<host>:/absolute/path`. If you'd like to hotlink into an SSH project, use a link of the format: `zed://ssh/[<user>@]<host>[:<port>]/<path>`.

## Supported platforms

The remote machine must be able to run Zed's server. The following platforms should work, though note that we have not exhaustively tested every Linux distribution:

- macOS 12.0 (Monterey) or later (Intel or Apple Silicon)
- Linux (x86_64 or arm64, we do not yet support 32-bit platforms)
- Windows (x86_64 or arm64)

## Configuration

The list of remote servers is stored in your settings file {#kb zed::OpenSettings}. You can edit this list using the Remote Projects dialog {#kb projects::OpenRemote}, which provides some robustness - for example it checks that the connection can be established before writing it to the settings file.

```json [settings]
{
  "ssh_connections": [
    {
      "host": "192.168.1.10",
      "projects": [{ "paths": ["~/code/zed/zed"] }]
    }
  ]
}
```

Zed shells out to the `ssh` on your path, and so it will inherit any configuration you have in `~/.ssh/config` for the given host. That said, if you need to override anything you can configure the following additional options on each connection:

```json [settings]
{
  "ssh_connections": [
    {
      "host": "192.168.1.10",
      "projects": [{ "paths": ["~/code/zed/zed"] }],
      // any argument to pass to the ssh master process
      "args": ["-i", "~/.ssh/work_id_file"],
      "port": 22, // defaults to 22
      // defaults to your username on your local machine
      "username": "me"
    }
  ]
}
```

There are two additional Zed-specific options per connection, `upload_binary_over_ssh` and `nickname`:

```json [settings]
{
  "ssh_connections": [
    {
      "host": "192.168.1.10",
      "projects": [{ "paths": ["~/code/zed/zed"] }],
      // by default Zed will download the server binary from the internet on the remote.
      // When this is true, it'll be downloaded to your laptop and uploaded over SSH.
      // This is useful when your remote server has restricted internet access.
      "upload_binary_over_ssh": true,
      // Shown in the Zed UI to help distinguish multiple hosts.
      "nickname": "lil-linux"
    }
  ]
}
```

If you use the command line to open a connection to a host by doing `zed ssh://192.168.1.10/~/.vimrc`, then extra options are read from your settings file by finding the first connection that matches the host/username/port of the URL on the command line.

Additionally it's worth noting that while you can pass a password on the command line `zed ssh://user:password@host/~`, we do not support writing a password to your settings file. If you're connecting repeatedly to the same host, you should configure key-based authentication.

## Remote Development on Windows (SSH)

Zed on Windows supports SSH remoting and will prompt for credentials when needed.

If you encounter authentication issues, confirm that your SSH key agent is running (e.g., ssh-agent or your Git client's agent) and that ssh.exe is on PATH.

### Troubleshooting SSH on Windows

When prompted for credentials, use the graphical askpass dialog. If it doesn't appear, check for credential manager conflicts and that GUI prompts aren't blocked by your terminal.

## WSL Support

Zed supports opening folders inside of WSL natively on Windows.

### Opening a local folder in WSL

To open a local folder inside a WSL container, use the {#action projects::OpenFolderInWsl} action and select the folder you want to open. You will be presented with a list of available WSL distributions to open the folder in.

### Opening a folder already in WSL

To open a folder that's already located inside of a WSL container, use the {#action projects::OpenWsl} action and select the WSL distribution. The distribution will be added to the `Remote Projects` window where you will be able to open the folder.

## Port forwarding

If you'd like to be able to connect to ports on your remote server from your local machine, you can configure port forwarding in your settings file. This is particularly useful for developing websites so you can load the site in your browser while working.

```json [settings]
{
  "ssh_connections": [
    {
      "host": "192.168.1.10",
      "port_forwards": [{ "local_port": 8080, "remote_port": 80 }]
    }
  ]
}
```

This will cause requests from your local machine to `localhost:8080` to be forwarded to the remote machine's port 80. Under the hood this uses the `-L` argument to ssh.

By default these ports are bound to localhost, so other computers in the same network as your development machine cannot access them. You can set the local_host to bind to a different interface, for example, 0.0.0.0 will bind to all local interfaces.

```json [settings]
{
  "ssh_connections": [
    {
      "host": "192.168.1.10",
      "port_forwards": [
        {
          "local_port": 8080,
          "remote_port": 80,
          "local_host": "0.0.0.0"
        }
      ]
    }
  ]
}
```

These ports also default to the `localhost` interface on the remote host. If you need to change this, you can also set the remote host:

```json [settings]
{
  "ssh_connections": [
    {
      "host": "192.168.1.10",
      "port_forwards": [
        {
          "local_port": 8080,
          "remote_port": 80,
          "remote_host": "docker-host"
        }
      ]
    }
  ]
}
```

## Zed settings

When opening a remote project there are three relevant settings locations:

- The local Zed settings (in `~/.zed/settings.json` on macOS or `~/.config/zed/settings.json` on Linux) on your local machine.
- The server Zed settings (in the same place) on the remote server.
- The project settings (in `.zed/settings.json` or `.editorconfig` of your project)

Both the local Zed and the server Zed read supported project settings. Zed forwards
your local user settings to the server, where server settings override them.

Git auto-fetch runs on the server and sends updated branch information to your
local Zed window. Enable `git.auto_fetch` in your user settings or the server's
settings. Git settings are not read from project `.zed/settings.json` files. See
[Auto Fetch](./reference/all-settings.md#auto-fetch) for configuration and credential
requirements.

Which settings file you should use depends on the kind of setting you want to make:

- Project settings should be used for things that affect the project: indentation settings, which formatter / language server to use, etc.
- Server settings should be used for things that affect the server: paths to language servers, proxy settings, agents and their MCP servers, etc.
- Local settings should be used for things that affect the UI: font size, etc.

Agent threads are an exception to the forwarding: how a remote thread's agent starts (its command, arguments and environment), the MCP servers it gets, and `agent.continue_after_usage_limit` come only from the server settings and the defaults, never from your local settings. See [Agent settings on the remote](#agent-settings-on-the-remote).

In addition any extensions you have installed locally will be propagated to the remote server. This means that language servers, etc. will run correctly.

## Proxy Configuration

The remote server will not use your local machine's proxy configuration because they may be under different network policies. If your remote server requires a proxy to access the internet, you must configure it on the remote server itself.

In most cases, your remote server will already have proxy environment variables configured. Zed will automatically use them when downloading language servers, communicating with LLM models, etc.

If needed, you can set these environment variables in the server's shell configuration (e.g., `~/.bashrc`):

```bash
export http_proxy="http://proxy.example.com:8080"
export https_proxy="http://proxy.example.com:8080"
export no_proxy="localhost,127.0.0.1"
```

Alternatively, you can configure the proxy in the remote machine's `~/.config/zed/settings.json` (Linux) or `~/.zed/settings.json` (macOS):

```json
{
  "proxy": "http://proxy.example.com:8080"
}
```

See the [proxy documentation](./reference/all-settings.md#network-proxy) for supported proxy types and additional configuration options.

## Initializing the remote server

Once you provide the SSH options, Zed shells out to `ssh` on your local machine to create a ControlMaster connection with the options you provide.

Any prompts that SSH needs will be shown in the UI, so you can verify host keys, type key passwords, etc.

Once the master connection is established, Zed will check to see if the remote server binary is present in `~/.zed_server` on the remote, and that its version matches the current version of Zed that you're using.

If it is not there or the version mismatches, Zed will try to download the latest version. By default, the remote host downloads it from this fork's [GitHub Releases](https://github.com/erykhad/the-zed/releases), but if you set: `{"upload_binary_over_ssh":true}` in your settings for that server, it will download the binary to your local machine and then upload it to the remote server.

If you'd like to maintain the server binary yourself you can. You can either download the prebuilt `zed-remote-server-*` files from this fork's [GitHub Releases](https://github.com/erykhad/the-zed/releases), or [build your own](./development.md):

```bash
cargo build --release --package remote_server
llvm-objcopy --strip-debug target/release/remote-server
```

Stripping debug symbols matches the packaging step in [`script/bundle-linux`](https://github.com/erykhad/the-zed/blob/main/script/bundle-linux) and keeps the binary closer to the size of Zed's prebuilt downloads. Prefer `llvm-objcopy` because GNU `objcopy` may not understand newer LLVM-emitted CREL sections.

The official Linux release builds a musl/static remote server. If you need that, follow the current target and flags in [`script/bundle-linux`](https://github.com/erykhad/the-zed/blob/main/script/bundle-linux); for x86-64 Linux, that looks like:

```bash
RUSTFLAGS="-C target-feature=+crt-static" cargo build --release --package remote_server --target x86_64-unknown-linux-musl
llvm-objcopy --strip-debug target/x86_64-unknown-linux-musl/release/remote-server
```

If you do this, you must upload it to `~/.zed_server/zed-remote-server-{RELEASE_CHANNEL}-{VERSION}` on the server, for example `~/.zed_server/zed-remote-server-stable-0.217.3+stable.105.80433cb239e868271457ac376673a5f75bc4adb1`. The version must exactly match the version of Zed itself you are using.

## Maintaining the SSH connection

Once the server is initialized, Zed will create new SSH connections (reusing the existing ControlMaster) to run the remote development server.

Each connection tries to run the development server in proxy mode. This mode will start the daemon if it is not running, and reconnect to it if it is. This way when your connection drops and is restarted, you can continue to work without interruption.

In the case that reconnecting fails, the daemon will not be re-used. That said, unsaved changes are by default persisted locally, so that you do not lose work. You can always reconnect to the project at a later date and Zed will restore unsaved changes.

If you are struggling with connection issues, you should be able to see more information in the Zed log `cmd-shift-p Open Log`. If you are seeing things that are unexpected, please file a [GitHub issue](https://github.com/erykhad/the-zed/issues/new/choose).

## Agent Threads on the Remote {#agent-threads-on-the-remote}

In a remote project (SSH, WSL or a dev container), agent threads run in a **Host** on the remote machine: one background process per remote user and Zed release channel. The Host runs the agents and keeps every thread going while Zed is away. Opening a remote project **Attaches** Zed to the Host, and closing the Agent Panel, a thread, the window or the project, or quitting Zed, only **Detaches**. A thread that nothing is Attached to keeps running, so closing your laptop lid, losing the network, or restarting or updating Zed doesn't stop a turn. Only **Stop** ends a turn.

While a thread is Detached:

- Permission prompts and agent questions wait until a Zed window Attaches again. The first answer from any window wins. A prompt nobody answers for 7 days is declined.
- If the agent needs you to sign in, the thread shows "Needs sign-in" and keeps your message until you sign in from any window.
- Queued messages keep going out as turns end.
- After a Claude usage limit, the Host continues the thread once the limit resets. See [Usage Limits](./ai/external-agents.md#claude-usage-limits).

The Threads Sidebar lists every thread on the Host for that project with its status, without loading each thread's history. A thread started in a linked Git worktree lists under the project opened at the main checkout. Opening a thread loads its latest turns, and earlier turns load as you scroll up. A second machine opening the same project sees and can drive the same threads: new threads appear and deleted ones disappear while it's connected, and renaming or archiving a thread shows on every machine.

Zed stays connected to a remote's Host only while a window for one of its projects is open. While the remote is unreachable, the sidebar keeps listing its threads with their **last known** status, and renaming and archiving them waits until Zed reconnects. "Thread needs you" notifications fire for any waiting thread on a Host Zed is connected to, including threads no window has open.

A thread you haven't sent a message in yet stays a draft in the Zed app where you're typing it. Remote threads this Zed app had before the Host stay in the sidebar marked "Not on the Host", and can't be renamed or archived. Opening one continues it on the Host, as the same thread. Other threads from before the Host are in the agent's own session history: import them from [Thread History](./ai/parallel-agents.md#importing-threads).

Agents that only speak ACP v1, such as [Cursor](./ai/external-agents.md#cursor), can't run in the Host. Zed starts them directly, as before, and their threads stop when Zed disconnects or quits.

### How long the Host runs

The Host starts when Zed first needs it on the remote. It stays up while any thread is running or waiting (for you or for a usage limit to reset), or while any Zed window is Attached. Once none is, it exits after 10 minutes. A Host that no Zed window has Attached to for 30 days exits even with running threads; their history stays, and they show as stopped.

An agent process that no thread is using stops after 10 minutes, and the next message to one of its threads starts it again and resumes the same session.

### Keeping threads alive on Linux

On Linux, systemd-logind can end all of your processes when your last session on the machine ends. That happens when `KillUserProcesses=yes` is set in `logind.conf` and lingering is off for your user. Then the Host, and every thread in it, stops when Zed disconnects, and Zed shows a warning. To keep threads running, enable lingering for your user on the remote:

```sh
loginctl enable-linger
```

### Agent settings on the remote {#agent-settings-on-the-remote}

The Host starts agents from the remote machine's settings, so two laptops can't start the same thread differently. A remote thread's agent command, arguments and environment, and the MCP servers it gets, come from the server settings on the remote (`~/.config/zed/settings.json` there) and the defaults. Your local `agent_servers` and `context_servers` settings don't apply to remote threads, except for ACP v1 agents that Zed starts directly. A change applies the next time the Host starts the agent, so a running thread isn't disrupted.

For example, to give remote threads an MCP server and a custom agent, add them to the server settings on the remote:

```json [settings]
{
  "context_servers": {
    "my-tools": {
      "command": "npx",
      "args": ["-y", "my-mcp-server"]
    }
  },
  "agent_servers": {
    "my-agent": {
      "type": "custom",
      "command": "/usr/local/bin/my-agent",
      "args": ["--acp"],
      "env": {}
    }
  }
}
```

MCP servers from extensions aren't available to remote threads, because the Host runs no extensions.

## Supported SSH Options

Under the hood, Zed shells out to the `ssh` binary to connect to the remote server. We create one SSH control master per project, and then use that to multiplex SSH connections for the Zed protocol itself, any terminals you open and tasks you run. We read settings from your SSH config file, but if you want to specify additional options to the SSH control master you can configure Zed to set them.

When typing in the "Connect New Server" dialog, you can use bash-style quoting to pass options containing a space. Once you have created a server it will be added to the `"ssh_connections": []` array in your settings file. You can edit the settings file directly to make changes to SSH connections.

Supported options:

- `-p` / `-l` - these are equivalent to passing the port and the username in the host string.
- `-L` / `-R` for port forwarding
- `-i` - to use a specific key file
- `-o` - to set custom options
- `-J` / `-w` - to proxy the SSH connection
- `-F` for specifying an `ssh_config`
- And also... `-4`, `-6`, `-A`, `-B`, `-C`, `-D`, `-I`, `-K`, `-P`, `-X`, `-Y`, `-a`, `-b`, `-c`, `-i`, `-k`, `-l`, `-m`, `-o`, `-p`, `-w`, `-x`, `-y`

Note that we deliberately disallow some options (for example `-t` or `-T`) that Zed will set for you.

## Known Limitations

- You can't open files from the remote Terminal by typing the `zed` command.
- Threads of agents that only speak ACP v1, such as Cursor, stop when Zed disconnects or quits. See [Agent Threads on the Remote](#agent-threads-on-the-remote).
- A WSL distribution that shuts down, for example after `wsl --shutdown`, stops its Host and threads. They show as stopped, and you can continue them.

## See also

- [Running & Testing](./running-testing.md): Run tasks, terminal commands, and
  debugger sessions while you work remotely.
- [Git Worktrees](./git.md#git-worktrees): Create and switch between linked
  Git worktrees. Zed supports the worktree picker in remote projects when the
  remote connection is active.
- [Configuring Zed](./configuring-zed.md): Manage shared and project settings,
  including `.zed/settings.json`.
- [Agent Panel](./ai/agent-panel.md): Use AI workflows in remote projects.
