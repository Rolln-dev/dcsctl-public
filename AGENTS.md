# Install and use dcsctl

This is the agent entry point for dcsctl, a Windows CLI and optional stdio MCP
server for DCS World clients and dedicated servers. Follow this guide when a user
asks you to install, configure, or operate it. Any agent that can read Markdown
and run commands on the Windows DCS host can use the CLI; MCP is optional.

## 1. Identify the host and requested profile

- Run commands in PowerShell on the Windows DCS host. If you are running on a
  different machine, establish an authorized way to execute there first.
- Check for an existing installation with
  `Get-Command dcsctl -ErrorAction SilentlyContinue`, then `dcsctl --version`
  and `dcsctl --help`. Reuse a working
  installation unless the task calls for an upgrade.
- Locate existing configuration and inspect DCS installation paths, Saved Games
  directories, profile kind (`server` or `client`), and running processes. Keep
  token and password values out of output. Ask for choices that local evidence
  and the user's request do not resolve.
- Preserve existing missions, players, hooks, and settings. When the user's
  request does not authorize interruption, obtain permission before restarting
  or stopping DCS, changing a running mission, kicking players, or sending chat.
  Installation alone does not authorize these operations.

**Done:** you know which Windows host and profile the task concerns and whether
an existing DCS session must be preserved.

## 2. Install the two executables

For Windows x64, prefer the prebuilt ZIP from this repository's
[latest release](https://github.com/Rolln-dev/dcsctl-public/releases/latest).
Resolve the release tag once, then download its `dcsctl-*-windows-x64.zip` and
`SHA256SUMS.txt` from that same release. Verify the ZIP's SHA256 using
`Get-FileHash -Algorithm SHA256` before extracting it. A checksum mismatch stops
installation; report the mismatch rather than running the download.

Extract into a staging directory and install into a user-writable folder, such
as a `dcsctl` folder under `$env:LOCALAPPDATA`. Preserve an existing `config.toml`.
Keep the supplied example configuration, README, license, and dependency notices.
Use absolute executable paths or add the installation folder to the current
session's PATH; a system-wide PATH change is unnecessary.

If building from an existing checkout with Rust and the Windows MSVC toolchain:

```powershell
cargo install --path . --locked
```

Both executables land in Cargo's bin directory. For distributable builds that
remove local compiler path prefixes, use the wrapper described in
[Running the checks](README.md#running-the-checks).

Before replacing an executable held open by an MCP session, arrange to close
that session. Keep existing configuration during upgrades.

**Done:** the installed `dcsctl.exe --version`, `dcsctl.exe --help`, and
`dcsctl-mcp.exe --help` succeed. Downloading files alone is not a verified install.

## 3. Configure and install the DCS hook

Read [Setup](README.md#setup) and [config.example.toml](config.example.toml).
Reuse the user's chosen config, or copy the example to a private `config.toml`.
Replace example paths with verified local paths, retain only needed profiles,
and generate a distinct random token for each profile. Keep the hook bound to
`127.0.0.1`; assign distinct hook ports to profiles that may run simultaneously.
The hook port is separate from DCS's multiplayer game port.

Generate tokens locally and write them directly to the config without printing
them in a transcript or putting them on command lines. Never commit the config,
installed hook connection settings, passwords, player UCIDs, or raw player/log
dumps. The example configuration contains placeholders, not usable credentials.

Each profile's Saved Games directory must already exist. A client needs its own
absolute `DCS.exe` path; server defaults must not supply client launch flags.
Use explicit `--config` and `--profile` selections during setup and automation.

Set `$Dcsctl` to the installed CLI's absolute path, `$Config` to the private
config's absolute path, and `$Profile` to the selected profile name. Then:

```powershell
& $Dcsctl --config $Config --json profiles
& $Dcsctl --config $Config --profile $Profile --json status
& $Dcsctl --config $Config --profile $Profile hook install
```

The last command writes `Scripts/Hooks/dcsctl_hook.lua` and `Config/dcsctl.lua`
under the selected Saved Games directory. Inspect/back up existing files before
replacing a customized installation. Install while the profile is stopped, or
coordinate the next restart without interrupting an unapproved live session.
The new hook/settings load when DCS next starts; installing files does not make
an already-running process use them.

Basic hook status and pause/resume do not need additional unsafe Lua API
configuration. If the task requires cross-state Lua execution, read the README's
requirements and preserve existing `Config/autoexec.cfg` settings when applying
the permissions that operation needs.

**Done:** config parses, the selected profile is correct, and the hook files are
installed. Report a pending authorized start/restart explicitly rather than
claiming the live connection is ready.

## 4. Verify and operate

Once the selected DCS profile has been started or restarted within the user's
authorized scope:

```powershell
& $Dcsctl --config $Config --profile $Profile hook ping
& $Dcsctl --config $Config --profile $Profile --json status
```

**Ready:** ping succeeds and status identifies the intended running profile with
a reachable hook. A PID alone proves only that the process was launched. When
DCS is stopped, installation can be complete but live verification is pending.

Put global options (`--config`, `--profile`, `--json`) before the command. Read
`--help` for the selected subcommand before using unfamiliar flags. Use `--json`
for automation, check exit codes, and inspect returned status after changes.

Read the corresponding README section before using these operations:

- [Command reference](README.md#command-reference): process, mission, pause,
  player, camera, screenshot, recording, and raw hook operations.
- [Test harness](README.md#test-harness): log waits, client join/slot/FLY,
  reversible file installs, scenarios, and cleanup requirements.
- [MCP server](README.md#mcp-server): optional agent integration and tool list.

Mission loads can start or restart a profile. Client loads can fall back to a
relaunch. Distinguish client and server operations and confirm the resulting
mission/readiness state. For multiplayer cleanup, stop clients before servers.
Mission creation/editing is a separate authoring task.

When a hook is unreachable, check the selected config/profile, installed hook,
matching credentials, DCS logs, and whether the client is minimized before
changing anything. A minimized client can stop pumping the hook; restore it
within the task's scope. Headless servers at the menu can also be unreachable;
read the README's headless caveat before treating that as failed installation.
Fix configuration mismatches rather than weakening authentication or opening
the listener to the network.

## Optional: connect an MCP client

Use [mcp-server.example.json](mcp-server.example.json) as a template. Set absolute
paths to the installed `dcsctl-mcp.exe` and private config in the user's actual
MCP client settings. Client configuration formats vary; use that client's
supported format instead of assuming every agent accepts `mcpServers` JSON.
Keep the CLI available for agents without MCP support.

The MCP client launches the server and owns its stdio; starting it in a shell
and waiting for an interactive prompt does not establish an MCP connection.
Reload the MCP session after changing the config, tokens, or server executable:
configuration is loaded at server startup. Verify `dcs_profiles`, then call
`dcs_hook_ping` and `dcs_status` with the selected `profile` when DCS is running.
Paths supplied to tools refer to the Windows DCS host.

`dcs_hooks_install` manages reversible test files; install dcsctl's own hook with
CLI `hook install`. Discover the current tool schemas instead of inventing tools.

## Completion report

Report the installed version, chosen profile/kind, config location, CLI or MCP
access method, and verification results. Name any remaining user action, such as
a deferred DCS restart or MCP reload. Keep credential values out of the report.
