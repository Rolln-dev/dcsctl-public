# dcsctl

Command-line control of DCS World clients and dedicated servers on Windows. Start,
stop and restart a selected profile, query status, pause or resume, and load or stop
missions. Servers also support mission lists, player kicks and broadcast chat.
The test harness adds log waits, client join/FLY, forced slots, screenshots, camera
control, reversible file installs and scenarios.

Version 0.3.2; available as Windows x64 release binaries or a Rust source build.

Two binaries from one Rust crate:

- `dcsctl`: a CLI with OS process control and a TCP/JSON client.
  `dcsctl-mcp` is the MCP server, on the same control layer.
- `hook/dcsctl_hook.lua`: a GameGUI hook inside the selected DCS client or server.
  It exposes live operations through `net.*`, `DCS.*` and the rendered GUI camera API.

Process start/stop happens at the OS level. Live control needs the installed hook
and a ticking DCS Lua environment; see the headless caveat below.

Originally ported from Python; the maintained implementation is Rust.

## Agent setup

Give your agent this instruction:

```text
Read https://github.com/Rolln-dev/dcsctl-public/blob/main/AGENTS.md and follow it
to install and configure dcsctl on my Windows DCS host. Reuse existing setup,
preserve running sessions, and verify the CLI and hook connection. Report any
remaining steps without exposing credentials.
```

[AGENTS.md](AGENTS.md) is the shared installation and operating guide. Agents
that do not automatically load agent instruction files can read it explicitly.
The CLI works without MCP; MCP setup is included as an optional path.

## Requirements

- Windows and a stable Rust toolchain; `Cargo.toml` sets edition 2021. The
  built binaries are native Windows executables with no runtime dependency.
- A DCS World client or dedicated server installation, according to profile kind.
- For cross-state Lua execution, the relevant `net.allow_unsafe_api` and
  `net.allow_dostring_in` permissions in the profile's `Config/autoexec.cfg`.
  Basic status/pause/resume needs no additional unsafe Lua API configuration.
- A rendered client for camera control and a visible foreground window for capture.
- The MCP server ships in the same crate, so it needs nothing extra.

## Setup

Download and extract the Windows x64 release, or install from source with
`cargo install --path . --locked`. Both executables must be on `PATH`.

Copy the example configuration, then edit the installation paths, Saved Games
root, profile directories, and both token placeholders:

```powershell
Copy-Item config.example.toml config.toml
notepad config.toml
```

Generate a different token for each profile, and paste it into your local config:

```powershell
[Convert]::ToHexString([System.Security.Cryptography.RandomNumberGenerator]::GetBytes(32))
```

Keep `config.toml` private. `--config/-c PATH` selects a config; otherwise
`DCSCTL_CONFIG`, `config.toml` in the current directory, then `config.toml`
beside the executable are checked in that order. An explicit path or environment
override that does not exist is an error, with no fallback.

Server profiles default to `kind = "server"` and inherit `[dcs]` executable and
launch arguments. Each profile needs a `writedir` under `saved_games`. Hook
`host`, `port` and `token` inherit `[hook]` unless overridden; code defaults are
`127.0.0.1`, 7790 and an empty token. Set a unique random token, keep the hook on
loopback and give each simultaneously running profile a distinct control port.

Install the dcsctl hook and its per-profile connection config, then restart that
profile to load it:

```powershell
dcsctl -p server hook install
dcsctl -p server start
dcsctl -p server hook ping
dcsctl -p server status
```

`hook install` writes `Scripts/Hooks/dcsctl_hook.lua` and `Config/dcsctl.lua`;
`hook uninstall` removes those files. It is separate from the reversible harness
`hooks install`, which snapshots test files and also has an MCP tool.

Install both binaries:

```powershell
cargo install --path . --locked
```

They land in `~\.cargo\bin`, which should be on `PATH`. A live MCP session holds
`dcsctl-mcp.exe` open, so stop that server before reinstalling.

### Client profiles

A client requires its own absolute executable path and defaults to empty launch
arguments, so it does not inherit server flags such as `--norender`. Example config:

```toml
[profiles.client]
kind = "client"
writedir = "DCS"
exe = 'C:/Program Files/Eagle Dynamics/DCS World/bin-mt/DCS.exe'
launch_args = ["--restarted"]
host = "127.0.0.1"
port = 7791
token = "use-a-unique-random-token"
```

`--restarted` matches observed client game-process arguments and bypasses the
Launcher on the tested build; this is version-dependent. Install the same hook:

```powershell
dcsctl -p client hook install
dcsctl -p client status
dcsctl -p client pause
dcsctl -p client unpause
```

Process discovery matches kind, executable and Saved Games writedir. A client
without `-w` uses `DCS`. Client `bin/DCS.exe` and `bin-mt/DCS.exe` in the same
install are equivalent; server executable matches stay exact. Ambiguous matches
are rejected. `ps` lists both clients and servers.

Client `mission load PATH` validates an existing local `.miz`. When that client
is already running and at the main menu (or can be returned there with
`mission stop`), the load calls `DCS.startMission` in the same process
(`"method": "in_place"`). `net.load_mission` still does nothing in single
player, and `DCS.startMission` is a no-op while a mission is running, so a
loaded mission is stopped back to the lobby first. A client that was launched
with `--mission` exits on that stop instead of returning to the menu; its actual
process command line is detected and it goes straight to restart. If the
in-place route fails or times out, or the client is not running, the load
stops the client and relaunches with `--mission PATH` (`"method": "restart"`).
`--restart` forces that relaunch. Client `mission stop` is live; mission
list/run/next/add/rm remain server-only and never edit client
`serverSettings.lua`. Stop clients before servers during multiplayer cleanup.

## Command reference

Put global options before the command:

```powershell
dcsctl [-p PROFILE] [-c CONFIG] [--json] [--timeout SECONDS] COMMAND
dcsctl --help
dcsctl --version
```

`--profile/-p` selects a client or server profile, defaulting to `default_profile`.
`--json` prints JSON; lifecycle and list-edit messages may be JSON strings rather
than structured results. Global `--timeout` defaults to 45 seconds. Stop, restart,
kill and mission process-exit waits require finite positive seconds per wait;
this is not a mission readiness deadline. Harness waits also default to 45 seconds.
`wait-log`, `client-join` and `start-mission` additionally accept `--timeout` after
the command. A launch returns a PID; query status or wait for logs to check readiness.

### Profiles and process lifecycle

| Command | Behavior |
| --- | --- |
| `profiles` | List configured profiles without tokens. |
| `ps` | List all running DCS clients and servers. |
| `status` | Report selected process and live hook status. |
| `start` | Launch selected profile; fails if already running. |
| `stop [--force]` | Request hook shutdown, then taskkill fallback; force skips graceful shutdown. |
| `restart [--force]` | Confirm exit before starting again. |
| `kill` | Force stop and confirm exit. |
| `hook install` | Install the dcsctl hook and connection config. |
| `hook uninstall` | Remove the dcsctl hook and connection config. |
| `hook ping` | Check reachability; exit 1 if there is no response. |

### Live mission and player control

| Command | Behavior |
| --- | --- |
| `pause`, `unpause` | Set mission pause state. |
| `players` | List connected players. |
| `kick ID [--message MSG]` | Server kick; `-m` alias, default reason `Kicked by dcsctl`. |
| `chat MESSAGE` | Broadcast to all players. |
| `mission list` | Server list live or from offline settings. |
| `mission load PATH [--restart]` | Server live switch or settings/start fallback. Client tries `DCS.startMission` in place, then relaunches with `--mission`; `--restart` forces the relaunch. |
| `mission run INDEX` | Run a one-based server entry, live or via settings/start fallback. |
| `mission next` | Advance server list, live or via settings/start fallback. |
| `mission add PATH [--temporary]` | Add server entry live or offline; temporary requires stopped profile. |
| `mission rm INDEX [--temporary]` | Remove one-based server entry; temporary saves original settings. |
| `mission stop` | Stop live mission; an offline server returns no mission running. |
| `mission restore` | Restore original settings after temporary edits; requires stopped server. |

### Harness commands

| Command | Behavior |
| --- | --- |
| `wait-log PATTERN [--file NAME] [--context N] [--from-end] [--timeout SECONDS]` | Wait for regex evidence. |
| `events [--after-seq N]` | Return recorded hook events newer than `N` (from the 64-entry ring). |
| `wait EVENT... [--after-seq N] [--timeout SECONDS]` [--restore] | Wait for any named hook event newer than `N` (defaults to current `event_seq`; 0 < timeout <= 600). |
| `client-join HOST [--port PORT] [--password PASSWORD] [--timeout SECONDS]` | Join MP; defaults port 10308, empty password. |
| `force-slot PLAYER SLOT [--side 0\|1\|2]` | Server assigns exact name or numeric ID; default blue (2). |
| `start-mission [--role-row N] [--timeout SECONDS]` [--restore] | FLY and verify unit/model time; MP also waits for slot, spawn marker and cockpit load; SP role row defaults to 0. |
| `camera set --pos X Y Z (--target X Y Z \| --forward X Y Z) [--zoom-steps N]` [--restore] | Set and hold client F11 pose. |
| `camera get` [--restore] | Read pose, hold state, and last-set view. |
| `camera release` [--restore] | Clear hold; reset zoom when running. |
| `camera view NAME [--unit UNIT]` [--restore] | Switch to a named DCS view (optionally cycle to `UNIT`). |
| `camera move [--yaw DEG] [--pitch DEG] [--zoom STEPS] [--distance M]` [--restore] | Move camera relative to current pose. |
| `time-scale get` / `time-scale set FACTOR` / `time-scale reset` [--restore] | Single-player client: read, set or reset (to 1x) the model time multiplier. |
| `screenshot PATH.png [--focus] [--method wgc\|desktop] [--restore]` | Capture selected window to a new PNG (`wgc` default, `desktop` PowerShell fallback). |
| `record start OUTPUT.mp4 [--fps N] [--max-seconds N] [--restore]` | Start background WGC/H.264 MP4 recording. |
| `record stop [--id ID]` | Stop active recording and finalize MP4. |
| `record OUTPUT.mp4 (--seconds N \| --until EVENT) [--timeout S] [--fps N] [--max-seconds N] [--restore]` | Record for N seconds or until hook event(s) fire. |
| `hooks install DEST=SOURCE ...` | Snapshot Hooks/ and autoexec.cfg and install test files. |
| `hooks restore` | Restore original bytes and remove additions. |
| `scenario SPEC.json --summary PATH.json` | Run JSON steps with automatic stop/restore. |

### Raw hook calls

| Command | Behavior |
| --- | --- |
| `call METHOD [--params JSON \| --params-file PATH] [--timeout SECONDS]` [--restore] | Send one raw hook request; print the hook result unchanged; default timeout 5 seconds. |

`--params` and `--params-file` are mutually exclusive; with neither, the request
carries no arguments. The file is read as UTF-8 (a leading BOM is stripped) and
must hold one JSON object, which becomes the request's `args`.

```powershell
dcsctl --json call lua.exec --params-file lua.json
```

`lua.exec`'s result carries the Lua return values as a JSON string under `json`,
which the caller decodes; `--json` prints the whole result object.

### Lua trials

| Command | Behavior |
| --- | --- |
| `trial MISSION.miz [--script PATH]... [--code LUA]... [--seconds N] [--until-event NAME] [--until-grace N] [--keep-going] [--event-pattern RE] [--stop] [--timeout S]` | Server: load the mission unchanged, inject Lua steps while paused, run, and report errors, events and log offsets. |

`trial` runs Lua against a mission without editing it. It loads `MISSION.miz`
through the normal `mission load` path, pauses the simulation, injects each
step through the hook's `lua.exec` in state `mission-env`, unpauses, then polls
the model clock and the new log bytes. Server profiles only; a client profile
is refused.

- `--script` and `--code` are steps in command-line order, one `lua.exec` each.
  A `--script` file is read by the hook with chunk name `=<file name>`, so a
  multi-megabyte Moose stays off the socket and a traceback names the file.
- `<mission>.try.json` is the sidecar: `before` steps run before the given
  steps and `after` steps after them, as items `{"file": PATH}` (resolved
  against the sidecar's folder) or `{"inline": LUA}`. A malformed sidecar fails
  before DCS is touched; using one is reported in `notes`.
- The run holds `<writedir>/.dcsctl-trial.lock` (PID and start time) for its
  whole duration, so a second trial from another dcsctl or dcsctl-mcp process is
  refused instead of overlapping. A lock whose PID is gone is reclaimed, with a note.
- Readiness: the load must write a fresh `Loading mission:` line into
  `Logs/dcs.log` past the byte offset recorded before the load, and `status`
  must then report `paused` or `in_mission`, so a previous mission's state can
  never satisfy a new trial. Readiness has its own 300 s budget from the load,
  enough for a cold server boot. `wall_seconds.load` runs until the mission is
  ready (live: cold boot 42 s, warm switch 1.8 s).
- Before the first step, `trial` runs `env.setErrorMessageBoxEnabled(false)` in
  `mission-env`. DCS's modal "Mission script error" box otherwise blocks the
  server's main thread, so the hook stops answering and the run cannot pause or
  report. The error still reaches `dcs.log`. A refusal is noted and the run goes on.
- The run stops at the first of: model time `start + --seconds`
  (`stopped_by: "seconds"`), a script error in the window (`"error"`, unless
  `--keep-going` runs on), `--until-grace` model seconds after the first
  `--until-event` event (`"event"`), or the wall deadline `--seconds + 150`
  counted from the unpause (`"deadline"`, which is reported with `ok: true` and a note).
- Afterwards the mission is paused and the server left running, or `--stop`
  stops the server. An infrastructure failure stops the server this run started.
- `errors` are the DCS `SCRIPTING` script errors in the window (message,
  traceback lines, deduplicated with counts); `events` are the lines matching
  `--event-pattern` (default `\[MMCP\]`) with their `key=value` fields parsed.
  `log_path`, `log_start` and `log_end` are byte offsets, so a caller can hand
  the window to moose-mcp `sim_log` as `since_byte`.

```powershell
dcsctl --json trial C:/tests/test.miz --script C:/moose/Moose.lua --code "env.info('TRIAL_OK')" --seconds 10
```

MCP's `dcs_lua` runs one payload with no trial: `code` or `file` (exactly one),
optional `state` (default `mission-env`) and `timeout`; it returns the decoded
`lua.exec` result. The CLI equivalent is `call lua.exec`.

## MCP server

The local stdio server `dcsctl-mcp` exposes 44 tools and is built on `rmcp`.
CLI and MCP share `src/control.rs` and the hook's TCP/JSON protocol.

```powershell
dcsctl-mcp.exe --help
dcsctl-mcp.exe --config "C:/dcsctl/config.toml"
```

The MCP client launches the server and owns stdin/stdout. Use
`mcp-server.example.json` for clients accepting an `mcpServers` object; update its
absolute paths when needed. `--config` (`-c` alias) selects the config, with the
same lookup as the CLI. Logs and startup errors use stderr; stdout contains only
MCP traffic.

| Tool | Behavior |
| --- | --- |
| `dcs_profiles` | List configured profiles and default, omitting tokens. |
| `dcs_processes` | List all DCS clients and servers. |
| `dcs_status` | Query selected process and live status. |
| `dcs_hook_ping` | Check installed hook reachability. |
| `dcs_start` | Launch selected profile and return PID. |
| `dcs_stop` | Stop and confirm exit; accepts `force`, `timeout` (default 45). |
| `dcs_restart` | Stop then launch; accepts `force`, `timeout` (default 45). |
| `dcs_pause` | Pause mission. |
| `dcs_resume` | Unpause mission. |
| `dcs_players` | List players. |
| `dcs_kick` | Server kick by `player_id`, optional `message`. |
| `dcs_chat` | Broadcast `message`. |
| `dcs_mission_list` | List server missions live or offline. |
| `dcs_mission_load` | Load host `path`. Clients try an in-place `DCS.startMission` (`restart` forces a relaunch); servers switch or boot. |
| `dcs_mission_run` | Run one-based server `index`. |
| `dcs_mission_next` | Advance server list. |
| `dcs_mission_add` | Add server `path`, live or offline, without harness snapshot. |
| `dcs_mission_remove` | Remove one-based server `index`, without harness snapshot. |
| `dcs_mission_stop` | Stop current mission; offline servers return no mission running. |
| `dcs_wait_log` | Wait for regex `pattern`; accepts `timeout`, `file`, `context`, `from_end`. |
| `dcs_events` | Return recorded hook events newer than `after_seq` (or all held). |
| `dcs_wait` | Wait for any event in `until` newer than `after_seq` (defaults to current `event_seq`), up to `timeout` (0 < t <= 600). |
| `dcs_client_join` | Join `host`; accepts `port`, `password`, `timeout`. |
| `dcs_client_leave` | Disconnect a client and wait until ready to join again; accepts `timeout`. |
| `dcs_force_slot` | Server moves `player` to `slot`, optional `side` (default 2). |
| `dcs_start_mission` | FLY; accepts `timeout`, zero-based SP `role_row` (default 0); on MP waits for slot, spawn marker in `dcs.log` and cockpit load. |
| `dcs_camera_set` | Hold `position` looking at `target` or along `forward`, optional `zoom_steps` (0..100). |
| `dcs_camera_get` | Read camera pose, hold state, and last-set view. |
| `dcs_camera_release` | Release hold; reset zoom when running. |
| `dcs_camera_view` | Switch to a named DCS view (`cockpit`, `external`, `external-me`, `flyby`, `flyby-jump`, `rear`, `chase`, `chase-arcade`, `fight`, `fight-ground`, `ground`, `ship`, `lso`, `map`, `free`, `free-jump`, `static`, `weapon`, `weapon-target`, `traffic`), optional `unit`. |
| `dcs_camera_move` | Move camera relative to current pose (`yaw`, `pitch` deg; signed `zoom` steps; F11 `distance` m). |
| `dcs_time_scale` | Single player: omit `factor` to read the model time multiplier; pass `factor` (`0.25`, `0.5`, `1`, `2`, `4`, ...) to set it (`1` resets). |
| `dcs_screenshot` | New PNG at host `path`; `method` (`wgc` default, or `desktop`), optional `focus` and `restore`. |
| `dcs_record_start` | Start background WGC/H.264 MP4 recording at `output` (`fps`, `max_seconds`, `restore`). |
| `dcs_record_stop` | Stop active recording (optional `id`), finalize MP4 and return stats. |
| `dcs_record` | Record to `output` for `seconds` or until `until` hook events fire (`timeout`, `fps`, `max_seconds`, `restore`). |
| `dcs_hooks_install` | Snapshot and install destination-to-source `files` mapping. |
| `dcs_hooks_restore` | Restore and verify original Hooks/ and autoexec.cfg bytes. |
| `dcs_mission_list_add` | Temporary add of server `path`; stopped profile only. |
| `dcs_mission_list_remove` | Temporary removal of server `index`; stopped profile only. |
| `dcs_mission_list_restore` | Restore settings and preexisting backup bytes; stopped server only. |
| `dcs_scenario` | Run `steps` and save summary at new host `path`. |
| `dcs_lua` | Run one Lua `code` or `file` in a DCS state; return the decoded `lua.exec` result. |
| `dcs_lua_trial` | Load `mission` unchanged, inject `steps`, run, and report errors, events and log offsets. |

Profile-specific tools accept optional `profile`, defaulting to the configured
profile. Paths refer to the Windows DCS host. Server list/run/next/add/remove and
kicks require server profiles. Load/run/next accept `timeout` (default 45) for
process-exit waits. Stop failures abort restart and subsequent settings edits.

Results contain structured JSON and the SDK text representation. Expected config,
hook, process and settings failures are tool errors (`isError`). Read-only and
destructive annotations describe side effects. Calls are serialized within each
MCP server process; use one server process for a given set of profiles.
Install the dcsctl hook through CLI `hook install` before live calls. MCP
`dcs_hooks_install` is the reversible test-file installer. There is no dedicated
MCP tool for dcsctl hook install/uninstall or arbitrary `lua.exec`.

## Test harness

The CLI and MCP server share the operations below. Install the current dcsctl hook
with `hook install` and restart the selected profile before using live verbs.

### Log waits

`wait-log` accepts a regex, `--file NAME` relative to `Logs/` (default `dcs.log`),
`--context 0..50` (default 2), `--from-end`, and `--timeout` (default 45 seconds).
Existing complete lines are searched by default; `--from-end` searches only bytes
appended after the call begins. Partial lines wait for newline. Rotation and
truncation reset the reader. Results include `matched`, `match`, `lines`, `file`,
and `offset` (bytes scanned, not a resume cursor). A missing match returns
`matched=false`; the CLI exits 1. Lines are truncated to 8192 characters before
matching. After-context is collected only until the original timeout expires.

### Join, slot and FLY

`client-join` accepts `--port`, `--password`, and `--timeout`; a timed-out join
can still be loading. Its default timeout remains 45 seconds. Success includes
`joined: true`, `loaded: true`, and `elapsed` seconds spent requesting and waiting.
It waits for the hook's `onMissionLoadEnd` signal for this join, then for `state`
`in_mission` or `paused` (`onSimulationStart`), which follows the client's `MsgClientRun`;
no `wait-log` is needed before slotting, and FLY is not required. A join sequence
rejects stale status, and readiness clears on join, load begin, mission end,
simulation stop, local disconnect and return to the main menu. Unconfirmed loads
raise `join timed out` instead of returning success.

A join that DCS accepts and then drops (wrong password, nothing listening, an
unknown host) raises `join failed: DCS disconnected with code N: <reason>` as soon
as the hook's `onNetDisconnect` for that `join_id` shows up, typically within a
second, instead of waiting out the timeout. The client stays usable: the next
`client-join` works with no restart. While an accepted join is in progress (until
its simulation starts or a disconnect ends it), a second `client-join` is refused
with `a join is already in progress`. `status` reports `joining`,
`last_disconnect` (`join_id`, `code`, `reason`) and `dialogs_cleared`.

`client-leave --timeout 45` (MCP `dcs_client_leave`, scenario `client_leave`)
disconnects the selected client with `net.stop_network()` and waits for repeated
status confirmation that it is disconnected and ready to join again. Success
returns `left`, `disconnected`, `ready_to_join`, `elapsed`, and `live`. A timeout
raises `leave timed out`; hook outages during the transition are retried. Server
profiles and clients that are not connected are errors. `mission stop` only stops
the simulation and keeps the network connection; use `client-leave` to disconnect.
Leave, a server kick and a failed join all end at the multiplayer browser, not the
main menu: DCS's own return path (`onShowMainInterface` → `openReturnScreen`)
returns a disconnected client there, and there is no API for the main menu short
of UI clicks. `client-join` works from either screen.

After a kick or a failed join, DCS shows a modal WARNING dialog. The hook hides
it within about a second, using MsgWindow's own `hide()` (what OK does), and only
when it is GameGUI's last message window showing exactly GameGUI's disconnect
text; any other dialog stays up. That dialog was what stopped a graceful client
`stop` after a kick (9 of 9 timed out with it up, 6 of 6 exited in 11-12 s
without it, 2026-11-03).

The same running client can join again after leave or a server kick. The hook
permits retained mission name/filename values only after an observed local network
disconnect, with no connected player. An accepted join or mission load consumes that
exception, protecting active multiplayer and single-player missions. `join_id`
never resets on leave, and each new join still waits for its own load callback.

`force-slot --side 0|1|2` selects spectators/red/blue
(default blue). Use an empty slot string for spectators; multicrew slots retain
their seat suffix, for example `101_2`. Duplicate player names require numeric ID.
`start-mission` accepts `--timeout` and optional zero-based SP `--role-row`
(default 0). If the role dialog is visible, it selects and reports that row before
FLY. Single-player role selection and FLY use the GUI `net.dostring_in` bridge;
multiplayer uses hook-local `net.spawn_player()`. Join uses hook-local
`net.start_client` and returns after a multiplayer mission is loaded. FLY waits
for a player unit, unpaused state and advancing model time. On a multiplayer
client FLY is stricter: it is not sent until the hook reports a slot, so run
`force-slot` first, and after FLY the poll also needs the
`MissionSpawn:spawnLocalPlayer` line in the client `dcs.log` at a byte offset
past the one recorded when FLY was sent, then a `status` that answers again -
the hook runs on the main thread, so that answer proves the ~9 s cockpit
load has finished and the cockpit is on screen. A timeout with no slot says to
`force-slot` first; a timeout with no spawn line says the client never spawned
the player. Neither MP path uses `net.dostring_in`, which is unavailable on
connected clients.

The automated tests exercise these flows using fake GUI and network boundaries.
DCS build changes can affect live behavior; verify the sequence on a disposable
profile before using it for an unattended session.

### Capture

Window capture (`screenshot` with default `--method wgc`, and `record`) uses Windows Graphics Capture (`GraphicsCaptureItem` + free-threaded `Direct3D11CaptureFramePool`), encoding PNGs via WIC and MP4/H.264 via Media Foundation `IMFSinkWriter` (hardware encoder first, software fallback).

- **Covered vs minimized:** WGC captures a window's own content even when other windows overlap it, without desktop overlays or cursor. Minimized windows have no surface content and are refused unless `--restore` (or `--focus`) is passed, which restores the window without focusing (`--restore`).
- **Single-player focus clock:** Single-player DCS only advances its sim clock while its window has focus. A covered SP client may show a frozen sim even though capture is working; client results include `foreground: bool`.
- **Yellow border:** On Windows 11, WGC attempts `GraphicsCaptureAccess::RequestAccessAsync(Borderless)` + `IsBorderRequired = false`; where the OS/package disallows borderless capture, the yellow capture border remains visible.
- **Legacy desktop fallback:** `screenshot --method desktop` keeps the original PowerShell `CopyFromScreen` helper, which requires a visible, unminimized, fully on-screen foreground window (`--focus` raises it, up to 3 attempts) and may include desktop overlays.

### Camera

Enter F11 while the mission is running: DCS ignores command 158 while paused.
The pose hold continues through a pause; read-back can lag by one frame.

Camera operations require a rendered client and GUI `Export` camera API; dedicated
servers are rejected. Set takes finite `position: {x,y,z}` and exactly one finite
`target` or `forward`; zero and vertical directions are rejected. Coordinates are
metres: x north, y up, z east. The pose is `{x=forward, y=up, z=right, p=position}`.
Only the pose is reapplied each tick. Mission stop or a reapplication error clears
the hold. Get returns `{pose, holding, view}` (`view` is the last view dcsctl set, or `null`/omitted if unknown).

#### Switching views (`camera view`)

`camera view NAME [--unit UNIT]` clears any F11 hold, refuses when paused or outside a mission, and sends `Export.LoSetCommand(id)`. Returns `{view, command, switched, pose}`, where `switched` indicates whether the camera pose changed (so `weapon` with no weapon in flight reports `switched: false`).

| View | `LoSetCommand` | Notes / Limits |
| --- | ---: | --- |
| `cockpit` | 7 | F1 player cockpit |
| `external` | 8 | F2 aircraft orbit; supports `--unit` |
| `external-me` | 21 | LCtrl+F2 player aircraft orbit |
| `flyby` | 9 | F3 fly-by |
| `flyby-jump` | 298 | LCtrl+F3 fly-by jump |
| `rear` | 359 | F4 rear camera |
| `chase` | 12 | LCtrl+F4 chase camera |
| `chase-arcade` | 383 | LShift+F4 arcade chase |
| `fight` | 14 | F5 combat view |
| `fight-ground` | 341 | LCtrl+F5 air-to-ground combat view |
| `ground` | 10 | F7 ground unit orbit; supports `--unit` |
| `ship` | 13 | F9 ship orbit; supports `--unit` |
| `lso` | 131 | LAlt+F9 carrier LSO platform |
| `map` | 15 | F10 2D theater map (`y=25000`) |
| `free` | 16 | F11 free camera (nearest airfield) |
| `free-jump` | 158 | LCtrl+F11 free camera at current point |
| `static` | 150 | F12 static object; supports `--unit` |
| `weapon` | 149 | F6 weapon in flight (`switched: false` if none) |
| `weapon-target` | 135 | LCtrl+F6 weapon-to-target (`switched: false` if none) |
| `traffic` | 11 | LCtrl+F12 civil traffic (requires traffic enabled) |

With `--unit NAME` (`external`, `ground`, `ship`, `static`), dcsctl verifies `NAME` exists in `LoGetWorldObjects("units")` before moving, sends `26` (View All) and cycles with the view's command across frames until `LoGetCameraPosition().p` is nearest to that unit, or fails after one full pass. Commands `1682`, `1691`, and `432` are never sent (they stall or hang public DCS 2.9.31).

#### Relative moves (`camera move`)

`camera move [--yaw DEG] [--pitch DEG] [--zoom STEPS] [--distance M]` moves relative to the current pose. Returns `{before, after, applied: {yaw, pitch, distance, zoom_steps_sent, fov_readback}}`.

- **Semantics:** in **orbit views** (`external`, `ground`, `ship`, etc.), positive `yaw` orbits right around the unit, positive `pitch` orbits up, and positive `distance` moves away from the unit. In **F11 (`free` / `free-jump` / active hold)** and **`cockpit`**, positive `yaw` turns the look direction right, positive `pitch` turns it up, and positive `distance` (F11) moves backward along forward.
- **F11:** computes the rotated/translated pose directly from `LoGetCameraPosition()` (pitch clamped to `[-89, 89]` deg), updates any active hold, defers read-back by 1 frame (since `LoGetCameraPosition()` lags 1 frame after `LoSetCameraPosition`), and may run while paused when `zoom` is 0/omitted.
- **Unit views:** closed-loop control watched via `LoGetCameraPosition()`: `32`/`33` + stop `214` for yaw (~39.2 deg/s in F2). Orbit pitch means **negative change in look pitch** (not elevation computed from the unit origin). Mouse axes `2008` and `2009` are displacement impulses, not held analog rates: live F2 probes measured 3.6 degrees per 0.005 pitch input. Distance gain grows with orbit radius (about 134 m per unit input at a roughly 12 m radius); it is not a constant speed. Pitch impulses are capped at 0.005; distance uses radius-scaled impulses capped at 0.005 with signed residual correction, reduced near the target, with 80 ms between readbacks. Distance uses the target unit's `LoGetWorldObjects("units")` position; one second without measurable radial progress returns `applied.distance_clamped=true` (a detected stall, not proof of a particular DCS maximum). No hard maximum was established. Refused when paused; `distance` is refused in `cockpit` and `static`. R4 live F2 validation: pitch -20/+15 achieved -20.25/+15.36 degrees (0.41/0.31 s); distance +20/-20 achieved +19.25/-19.48 m (0.73/0.72 s); yaw +90 achieved +89.54 degrees (1.24 s). Other orbit classes remain unverified.
- **Zoom:** paced across frames (`334`/`336` + `335`/`337` external, `39`/`40` + `289`/`290` cockpit). `applied` reports `zoom_steps_sent` and `fov_readback: false` (DCS `LoGetCameraPosition()` does not report FOV).

`camera set --zoom-steps N` (`zoom_steps` over MCP) accepts integers 0..100.
Omitting it preserves zoom. A supplied count resets with external command 338,
repeats zoom-in 334 N times at least 40 ms apart, and always attempts stop 335,
including after a failed input. Dedicated hook verb `camera.zoom` owns the paced
sequence and its deferred reply; GameGUI never sleeps. The hook call is allowed
30 seconds to finish it.
Paused zoom requests fail before changing pose, hold or zoom; callers must resume
explicitly. `zoom=None` is accepted and sends no zoom, so camera_sweep.py keeps
working; every other legacy `zoom` value raises an error naming `zoom_steps`.
CLI/MCP expose only the new argument. Command 2012 does not narrow F11 on DCS 2.9.31 and is removed.
`camera.zoom` is a new hook verb: run `hook install` on each client profile while
DCS is stopped, or `--zoom-steps` fails with `unknown cmd`.

`camera release` clears the hold and resets to default zoom with 338 in a running
mission. While paused it leaves zoom alone and reports `paused: true` and
`zoom_reset: false`; it does not resume DCS.

Reference calibration from dcs-mod-fclp, 2026-10-31:

| Steps | Approximate horizontal FOV |
| ---: | ---: |
| 0 | 78° |
| 8 | 72° |
| 18 | 47° |
| 20 | 33° |
| 100 | 3° |

Measured fixed-pose verification for this fix (2026-10-31):

| Steps | Same two trunks, span | Scale vs default | Horizontal FOV, calibrated from 78 degrees |
| ---: | ---: | ---: | ---: |
| 0 | 10 px | 1.00x | 78 degrees |
| 18 | 21 px | 2.10x | about 42 degrees |
| 50 | 314 px | 31.40x | about 3 degrees |
| 100 | 314 px | 31.40x | about 3 degrees |
| 0 again | 10 px | 1.00x | 78 degrees |

The small default-view baseline limits manual scale precision to roughly 15%.
Independent feature registration measured 2.088x at 18 steps (42.4 degrees),
0.999996x for the repeated 0, and 0.999998x across the pause at 100 steps.
The paused zoom request was refused with unchanged pose/hold. Running release
restored default framing (0.999993x versus the first 0). Paused release reported
that reset was skipped; DCS changed orientation after the hold cleared, so its
sky capture is not used for FOV measurement. No focus-validation failures occurred.

Steps are nonlinear and only roughly repeatable; calibrate each run from image
landmarks, rather than camera read-back.

Historical FAIL (2026-10-31, previous axis implementation): command 2012 at -1
and 0 gave unchanged framing while running; the +1 capture failed foreground
validation. This remains history, superseded by the external-command test above.

```powershell
dcsctl -p client camera set --pos 1000 200 3000 --target 1100 0 3000 --zoom-steps 18
dcsctl -p client camera get
dcsctl -p client screenshot C:/tests/camera.png --focus
dcsctl -p client camera release
```

### Time scale (single player)

`time-scale get|set FACTOR|reset` (MCP `dcs_time_scale`, scenario `time_scale`, hook verbs `time.get` and
`time.set`) reads and changes the model time multiplier of a single-player mission on a rendered client.
`status` also reports `time_scale` there (`null` at the lobby, in multiplayer and on servers).

DCS moves along one ladder:
`Export.LoSetCommand(53)` (LCtrl+Z) goes one rung up, `191` (LAlt+Z) one rung down and `246` (LShift+Z) straight
to 1x. Below 1x each step halves down to a floor of `1/64`; above it the rungs are `2..20` (step 1), `30..100`
(step 10), then `200, 300, ...` (step 100) with no ceiling found up to 17400x. dcsctl accepts exactly
`0.015625, 0.03125, 0.0625, 0.125, 0.25, 0.5, 1, 2-20, 30-100 (step 10), 200-1000 (step 100)` and refuses any
other factor before sending input; above 1000x frames get very slow.

`time.set` runs as a paced job: `246` first when the target is 1x or on the other side of 1x, then up to 64
`53`/`191` inputs in one frame (they stack), each batch confirmed by `LoGetModelTimeAcceleration()` on a later
frame (DCS shows the new value on the next frame). It fails after 2 s of frames without the expected read-back,
128 inputs or 20 s, and aborts when the mission stops or the main menu opens. A factor already in effect answers
`steps_sent: 0` at once. The reply is `{before, time_scale, steps_sent, elapsed}`.

Refusals: dedicated servers, multiplayer (time acceleration cannot change there), no rendered `Export` API,
no loaded mission, and setting while paused: DCS neither applies nor shows the inputs while paused but queues
them and applies them all on unpause. Reading works while paused. With DCS covered and unfocused it works the same
in development tests. Minimized, DCS stops running frames, so the whole hook stops
answering (calls time out) until the window is restored.

**Minimized client.** Hook no-response errors identify a minimized client. Pass `--restore` to
`time-scale get|set|reset`, any `camera` command, `start-mission`, `wait`, or `call` to restore
without taking focus before calling the hook. Matching MCP tools and scenario operations accept
`restore: true` (default false); servers ignore it. Scenario `call` accepts `command`, optional hook `args`, `timeout` (default 5 seconds), and `restore`. There is no raw-call MCP tool; the existing tool count is unchanged. Running client `status` includes
`window: {minimized, foreground}`, or null if no main window exists.

```powershell
dcsctl -p client time-scale set 4
dcsctl -p client time-scale get
dcsctl -p client time-scale reset
```

### Reversible installs and mission edits

File install/restore and temporary mission edits require stopped profiles.
Temporary mission edits preserve server settings and its preexisting backup bytes.
MCP `files` is a destination-to-source mapping; destinations must be
`Scripts/Hooks/NAME` or `Config/autoexec.cfg`. For example:

```powershell
dcsctl -p server hooks install Scripts/Hooks/test.lua=C:/tests/test.lua
dcsctl -p server hooks restore
dcsctl -p server mission add C:/tests/test.miz --temporary
dcsctl -p server mission restore
```

Snapshots persist in `<writedir>/.dcsctl-harness/hooks` or `missions` until restored.
New snapshots never overwrite existing snapshots; further temporary mission edits
reuse the saved original. Restoration validates saved SHA-256 hashes and verifies
restored bytes; failed cleanup retains recovery data.
Separate commands require explicit restoration. The scenario runner restores
automatically when the run succeeds and when a step fails. An interrupted
process, host crashes or forced termination leave persistent snapshots for the
restore commands.

### Scenarios

Scenario specifications contain 1..100 steps as JSON arrays of `{profile, operation, args}` objects.
MCP takes that array directly plus a new summary `path`. All participating
profiles must initially be stopped, have distinct writedirs and no active
snapshots. Save the summary outside participating profile directories. Supported
operations are `start`, `status`, `mission`, `wait_log`, `events`, `wait`,
`client_join`, `client_leave`, `force_slot`, `start_mission`, `camera`, `time_scale` (optional `factor`; omitted or `null` reads), `screenshot`, `record_start`, `record_stop`, `record`, `hooks_install`, and
`set_pause` (with `paused: false` to unpause the server before client FLY), and
`lua_trial` (the Lua trial arguments, with `mission` and `steps` required);
args use the shared control method parameter names (mission takes `command`, `path` or
`index`; camera takes `action: "set"|"get"|"release"` and the pose arguments above;
screenshot accepts `focus: true`). A basic server test, saved as `scenario.json`, is:

```json
[
  {"profile": "server", "operation": "mission", "args": {"command": "load", "path": "C:/tests/test.miz"}},
  {"profile": "server", "operation": "wait_log", "args": {"pattern": "TEST_READY", "timeout": 120, "context": 0}},
  {"profile": "server", "operation": "status"}
]
```

Run the saved specification:

```powershell
dcsctl scenario scenario.json --summary C:/tests/summary.json
```

For passworded joins, use `"password_env": "DCS_SCENARIO_PASSWORD"` in
`client_join` args instead of `password`. The variable must be set and nonempty
in the process running the scenario: the CLI inherits its PowerShell session's
environment; `dcs_scenario` reads the MCP server process environment, not the
caller's. This scenario-only argument is resolved before any side effect, without
changing the spec. It cannot accompany `password` or appear on other operations.
Plain `password` still works. Resolved credentials are redacted from results and
errors and never stored as arguments in summaries. Add a `wait_log` step for the
current client session's `loadMission Done` before slotting: join can report
success while loading is still in progress.

Mission settings are snapshotted before any processes start. The runner aborts
after a failed step or missing log match, stops participating clients before
servers, and restores its own settings/hooks snapshots. It writes step results,
durations and cleanup outcomes to the summary after each operation. Credentials
and raw step arguments are omitted. A cleanup or report-write failure makes the
overall result unsuccessful. Use run-specific log markers to avoid stale matches.

## Events

The GameGUI hook records the last 64 lifecycle and network events with a monotonic `event_seq` and a per-load `boot_id`:

- `mission_load_begin`, `mission_load_end`
- `sim_start`, `sim_stop`, `sim_pause`, `sim_resume`
- `main_menu`, `net_connect`, `net_disconnect`, `net_mission_end`
- `player_connect`, `player_disconnect`, `player_slot`
- `join_end` (`data.outcome`: `"sim_start"` or `"disconnect"`, `data.join_id`)
- `time_scale` (`data.before`, `data.time_scale`) after a `time.set` that changed the multiplier

## How it works

The client sends one newline-delimited JSON request with `token`, `cmd` and `args`
to the profile's `host:port`. The reply has `ok` and either `result` or `error`.
The hook binds a non-blocking socket when loaded.

### Arbitrary Lua

Hook verb `lua.exec` accepts `code` or `file` (exactly one), optional `state`
(default `mission-env`) and `name` (default `=dcsctl-exec`, `=<file name>` for a
file step). A `file` is read by the hook through `io.open`, so a 5 MB framework
never crosses the socket, and its leading UTF-8 BOM is dropped (DCS refuses one).
The mission scripting environment, where MOOSE
and mission globals live, is reached through `net.dostring_in("mission", ...)`
and `a_do_script`, with JSON pushed back through the `gui` state. It is not the
plain `scripting` state. Other state names except `gui-local` go directly to `net.dostring_in`.

Code is compiled with `loadstring` under the supplied name and run under `xpcall`.
Globals persist for hot reload. The reply is `{state, json}`, where `json` is a
string with `ok`, `values`, `count` and captured `print` lines in `output`. Failures
include `phase`, `error` and runtime `traceback` where available. Encoding cuts
cycles, limits table depth to 4 and entries to 200, truncates strings after 20000
characters and summarizes MOOSE objects as `{__class,__name}`. JSON is built by
hand because `net.lua2json` is unavailable in the scripting state.

State `gui-local` executes directly in the hook's GUI state. Use it for connected
multiplayer clients: `net.dostring_in` returns nil there for every state, even
with allow-lists. Before joining MP, cross-state calls can work. Arbitrary Lua
needs relevant API permissions; keep the hook on loopback with a real token.

### Tick sources and headless caveat

`UpdateManager.add` pumps GUI frames at the menu and during pause, allowing
`unpause` and lobby control on rendered clients. It throttles to about 2 Hz when
minimized. `onSimulationFrame` pumps running missions, including when minimized.
Status reports `tick_source`, `ticks` and `since_last_tick`. Without UpdateManager,
the hook degrades to `simulation_frame_only`, so only mission ticks are available.

On a `--norender` dedicated server, UpdateManager loads but does not tick at the
idle lobby (`ssIdle`): there is no render loop. The hook cannot answer there.
Process-level start/stop/status/ps still work regardless of live hook state.

### State-aware mission control

A reachable hook reports lifecycle state: `starting`, `in_mission`, `paused` or
`at_lobby`. If the process runs but the hook is unreachable, status reports
`idle`. No process means `stopped`.
Mission routing tests hook reachability, so a reachable rendered lobby can accept
live commands too. Unreachable does not by itself prove the process is at a lobby.

For servers, load/run/next switch live when the hook answers. Otherwise they edit
`Config/serverSettings.lua` and start a stopped server, or force-stop an idle
process before editing and restarting. Confirmed exit prevents DCS overwriting
settings on shutdown. Offline list/add/rm read or edit settings without restarting.
Client loads validate the `.miz`, try in-place loading, then fall back to restarting
with `--mission`. Processes launched with `--mission` go straight to restart.

Settings writes first save `serverSettings.lua.dcsctl.bak`, validate with `luac -p`
when available, and restore that backup on syntax failure. Harness snapshots
preserve both settings and any preexisting backup for byte-identical restoration.

## Running the checks

```powershell
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

Rust tests use temporary files, fake DCS APIs and mocked lifecycle calls; they do
not start, stop or contact a real DCS. `tests/hook_lifecycle.rs` runs `tests/hook_lifecycle.lua` against the real hook
with fake GUI/network APIs; it needs `lua` 5.1 on `PATH` and prints a skip line
when it is absent. These Lua 5.1 checks cover lifecycle ticks, join/slot/FLY and
camera behavior. They can also run separately:

```powershell
lua tests/hook_lifecycle.lua
luac -p hook/dcsctl_hook.lua
git diff --check
```

`src/goldens.json` holds byte fixtures for the library's own tests: the
serverSettings writer output and the hook socket payload.

Build portable release binaries with:

```powershell
pwsh -File scripts/cargo.ps1 build -p dcsctl --locked --release --bins
```

The wrapper removes local checkout and user-directory prefixes from compiler
paths. Configuration discovery uses runtime locations and embeds no build folder.
Run the same wrapper for `check` and `test` to reuse its build cache.

LuaLS uses the checked-in Lua 5.1 settings. If you maintain DCS Lua definition
libraries locally, add their paths to a private editor configuration.

## Project layout

```text
config.toml                install paths, profiles and hook credentials
mcp-server.example.json    stdio MCP client configuration example
Cargo.toml                 crate, dependencies and the two binaries
.luarc.json                LuaLS config for Lua 5.1 and DCS globals
src/
  lib.rs                   module wiring, shared helpers and test utilities
  cli.rs                   argument parsing and command dispatch
  control.rs               shared structured control operations
  mcp.rs                   stdio MCP server and tool registry
  config.rs                config loading and profile resolution
  process.rs               process discovery, launch and taskkill
  client.rs                TCP/JSON hook client
  hookinstall.rs           dcsctl hook/config installation and removal
  capture.rs               Windows window focus and PNG capture
  harness.rs               log waits and persistent verified file snapshots
  scenario.rs              declarative steps, reporting and cleanup
  trial.rs                 Lua trial runs: injection, log window, report
  serversettings.rs        offline server settings parsing and edits
  goldens.json             byte fixtures for settings and hook payload tests
  mcp_tools.json           the 44 tool schemas; tools/list serves a compact form
  bin/
    dcsctl.rs              dcsctl binary entry point
    dcsctl-mcp.rs          dcsctl-mcp binary entry point
hook/
  dcsctl_hook.lua          DCS GameGUI hook source
  .luarc.json              LuaLS config for Lua 5.1 and DCS globals
tests/
  hook_lifecycle.rs        runs the Lua hook test under standalone Lua 5.1
  hook_lifecycle.lua       hook lifecycle and camera checks with fake GUI
  spawn_inherit.rs         spawned processes must not inherit stdout
scripts/cargo.ps1          Cargo wrapper with portable compiler source paths
config.example.toml        fictional server and client configuration
LICENSE                    MIT license
```

## License

[MIT](LICENSE). Copyright (c) 2026 Rolln-dev.

Dependencies retain their own licenses; see [third-party notices](THIRD-PARTY-NOTICES.txt).
