---GameGUI hook for DCS clients/servers: opens an authenticated local TCP listener.
---Controls missions and processes; rendered-client camera holds re-apply pose each tick; zoom inputs run between frames.
--[[============================================================================
  dcsctl_hook.lua  —  GameGUI hook for the `dcsctl` command-line server tool.

  Opens a small, non-blocking TCP listener inside the DCS server GUI process and
  answers newline-delimited JSON control requests over localhost. Each request is
  dispatched to a fixed table of verbs backed by the DCS `net.*` / `DCS.*` API
  (pause, mission list/load, players, chat, stop, shutdown, and lua.exec, which
  runs Lua in the mission scripting state; used by moose-mcp's moose_exec).

  Install: copy into  Saved Games\<writedir>\Scripts\Hooks\  and (optionally)
  drop a config at  Saved Games\<writedir>\Config\dcsctl.lua  of the form:
      return { host = "127.0.0.1", port = 7790, token = "your-secret" }
  The `dcsctl hook install` command writes both files for you.

  Notes / limitations:
   * UpdateManager pumps rendered GUI frames at the menu and while paused;
     onSimulationFrame also pumps in missions. Headless idle servers have no GUI
     frames and must use the host's offline settings/startup fallback.
   * Requires the privileged net API, already enabled here via autoexec.cfg
     (net.allow_unsafe_api / net.allow_dostring_in).
==============================================================================]]

---LuaSocket (bundled with DCS).
local socket = require("socket")

---Which frame source pumps the socket: the lobby/menu tick, the sim tick, or sim only (no UpdateManager).
---@alias DcsctlTickSource "update_manager"|"simulation_frame"|"simulation_frame_only"

---Coarse server state, from the lifecycle callbacks.
---@alias DcsctlState "starting"|"in_mission"|"at_lobby"|"paused"

---Listener settings; Saved Games\<writedir>\Config\dcsctl.lua may override them.
---@class DcsctlConfig
---@field host string Address to listen on (default 127.0.0.1).
---@field port integer TCP port to listen on (default 7790).
---@field token string Shared secret every request must carry; empty = no authentication.

---A connected client waiting for a request line or a paced camera/wait reply.
---@class DcsctlClient
---@field sock table LuaSocket TCP client (non-blocking).
---@field buf string Part of the request line received so far.
---@field zoom DcsctlZoomJob? Pending zoom sequence, absent for ordinary requests.
---@field camera_job DcsctlCameraJob? Pending view/move sequence, absent for ordinary requests.
---@field wait_job DcsctlWaitJob? Pending event wait, absent for ordinary requests.
---@field time_job DcsctlTimeJob? Pending time.set sequence, absent for ordinary requests.

---One recorded lifecycle or network event in the hook's ring buffer.
---@class DcsctlEvent
---@field seq integer Monotonic sequence number (starts at 1).
---@field name string Event name.
---@field t number LuaSocket wall timestamp (socket.gettime()).
---@field model_time number? DCS model time when available.
---@field data table? Optional event payload.

---Pending event wait request held open until a matching event or deadline.
---@class DcsctlWaitJob
---@field wait_job boolean Always true.
---@field until_set table<string, boolean> Set of event names that satisfy the wait.
---@field after_seq integer Only events with seq > after_seq can match.
---@field deadline number LuaSocket wall timestamp at which the wait times out.

---State of the hook.
---@class DcsctlHook
---@field cfg DcsctlConfig Listener settings.
---@field server table? LuaSocket TCP server, once bound.
---@field clients DcsctlClient[] Connections waiting for a full request line.
---@field tick_source DcsctlTickSource Which frame source is pumping the socket now.
---@field ticks integer Pump ticks since the hook loaded.
---@field last_tick number os.clock() at the last pump tick.
---@field state DcsctlState Coarse server state.
---@field boot_id string Random identifier unique to this hook load.
---@field event_seq integer Monotonic counter of emitted events (starts at 0).
---@field events DcsctlEvent[] Ring of the last 64 emitted events (oldest to newest).
---@field join_id integer Sequence identifying the latest accepted join request.
---@field mission_loaded boolean Whether the current mission finished loading.
---@field disconnect_observed boolean A local network disconnect occurred after the last mission load/join.
---@field joining boolean An accepted join request has not yet ended in a started simulation or a disconnect.
---@field last_disconnect DcsctlDisconnect? The latest local network disconnect, for failed-join and kick reports.
---@field dialog_watch_until number LuaSocket time until which GameGUI's disconnect warning is cleared; 0 = off.
---@field dialog_next_check number LuaSocket time of the next disconnect-warning check.
---@field dialogs_cleared integer Disconnect warnings hidden since the hook loaded.

---One local network disconnect as onNetDisconnect reported it.
---@class DcsctlDisconnect
---@field join_id integer The join sequence current when the disconnect arrived.
---@field code integer? DCS network disconnect code (net.ERR_*).
---@field reason string? DCS disconnect reason text.

---Maximum number of events retained in dcsctl.events.
---@type integer
local MAX_EVENTS = 64

---Generates a random boot_id unique to this hook load.
---@return string boot_id Hex identifier.
local function make_boot_id()
  local frac = math.floor((socket.gettime() % 1) * 1000000)
  local clk = math.floor((os.clock() % 1) * 1000)
  math.randomseed(os.time() + frac + clk)
  return string.format("%08x%08x", math.random(0, 0x3fffffff), math.random(0, 0x3fffffff))
end

---Hook state.
---@type DcsctlHook
local dcsctl = {
  cfg = { host = "127.0.0.1", port = 7790, token = "" },
  server = nil,
  clients = {},
  -- Which frame source is actively pumping the socket:
  --   "update_manager"      -> lobby/menu tick (UpdateManager), used out of sim
  --   "simulation_frame"    -> sim tick, used while a mission runs
  --   "simulation_frame_only" -> degraded: UpdateManager unavailable on this build
  tick_source = "update_manager",
  ticks = 0,            -- total pump ticks since load
  last_tick = 0,        -- os.clock() at the last pump tick
  state = "starting",   -- coarse server state, from lifecycle callbacks
  boot_id = make_boot_id(),
  event_seq = 0,
  events = {},
  join_id = 0,
  mission_loaded = false,
  disconnect_observed = false,
  joining = false,
  last_disconnect = nil,
  dialog_watch_until = 0,
  dialog_next_check = 0,
  dialogs_cleared = 0,
}

---Writes an INFO line under the [dcsctl] tag.
---@param msg string Text to log.
local function log_info(msg)
  log.write("[dcsctl]", log.INFO, msg)
end

---Writes an ERROR line under the [dcsctl] tag.
---@param msg string Text to log.
local function log_err(msg)
  log.write("[dcsctl]", log.ERROR, msg)
end

--------------------------------------------------------------------------------
-- Config
--------------------------------------------------------------------------------

---Applies Config\dcsctl.lua (host, port, token) over the defaults; a missing or broken file keeps the defaults.
local function load_config()
  local path = lfs.writedir() .. [[Config\dcsctl.lua]]
  local f = io.open(path, "r")
  if not f then
    log_info("no Config\\dcsctl.lua; using defaults (" .. dcsctl.cfg.host .. ":" .. dcsctl.cfg.port .. ")")
    return
  end
  local chunk = f:read("*all")
  f:close()
  local fn, err = loadstring(chunk)
  if not fn then
    log_err("failed to parse Config\\dcsctl.lua: " .. tostring(err))
    return
  end
  local ok, t = pcall(fn)
  if not ok or type(t) ~= "table" then
    log_err("Config\\dcsctl.lua did not return a table: " .. tostring(t))
    return
  end
  if t.host  then dcsctl.cfg.host  = t.host  end
  if t.port  then dcsctl.cfg.port  = t.port  end
  if t.token then dcsctl.cfg.token = t.token end
end

--------------------------------------------------------------------------------
-- JSON (DCS provides net.lua2json / net.json2lua in this environment)
--------------------------------------------------------------------------------

---Encodes a reply as JSON.
---@param tbl table Reply table.
---@return string json The JSON text, or a fixed error object if encoding fails.
local function encode(tbl)
  local ok, s = pcall(net.lua2json, tbl)
  if ok and type(s) == "string" then return s end
  return '{"ok":false,"error":"json encode failed"}'
end

---Decodes a request line.
---@param str string JSON text.
---@return table? request The decoded object, or nil if the text isn't a JSON object.
local function decode(str)
  local ok, t = pcall(net.json2lua, str)
  if ok and type(t) == "table" then return t end
  return nil
end

--------------------------------------------------------------------------------
-- Verb handlers.  Each takes an args table and returns a result value (any),
-- or raises (via error) to produce {ok=false,error=...}.
--------------------------------------------------------------------------------

--- Safe single-attribute player lookup.
---@param id integer Player id.
---@param attr string Attribute name, e.g. "name", "ucid", "side".
---@return any value The attribute, or nil if the lookup fails.
local function pget(id, attr)
  local ok, v = pcall(net.get_player_info, id, attr)
  if ok then return v end
  return nil
end

---A verb handler: takes the request's args, returns the result or raises an error.
---@alias DcsctlHandler fun(args: table): any

---Verb handlers by command name.
---@type table<string, DcsctlHandler>
local handlers = {}

---World vector in DCS coordinates: x north, y up, z east (metres for positions).
---@class DcsctlCameraVector
---@field x number North component.
---@field y number Vertical component.
---@field z number East component.

---Camera transform accepted and returned by the GUI Export camera API.
---@class DcsctlCameraPose
---@field x DcsctlCameraVector Unit forward direction.
---@field y DcsctlCameraVector Unit up direction.
---@field z DcsctlCameraVector Unit right direction.
---@field p DcsctlCameraVector World position in metres.

---Rendered GUI camera API, obtained without loading Export.lua.
---@class DcsctlCameraExport
---@field LoSetCameraPosition fun(pose: DcsctlCameraPose) Apply a camera transform.
---@field LoGetCameraPosition fun(): DcsctlCameraPose Read the current transform.
---@field LoSetCommand fun(command: integer, value: number?) Select a view or set an axis.
---@field LoGetWorldObjects (fun(kind: string?): table<any, table>)? List world objects by category.

---Desired transform re-applied by both frame sources until release or mission stop.
---@type DcsctlCameraPose?
local camera_hold

---View name last set by dcsctl, or nil when unknown or outside a mission.
---@type string?
local camera_view

---Named DCS views and their LoSetCommand IDs (never includes 1682, 1691, or 432).
---@type table<string, integer>
local CAMERA_VIEWS = {
  cockpit = 7,
  external = 8,
  ["external-me"] = 21,
  flyby = 9,
  ["flyby-jump"] = 298,
  rear = 359,
  chase = 12,
  ["chase-arcade"] = 383,
  fight = 14,
  ["fight-ground"] = 341,
  ground = 10,
  ship = 13,
  lso = 131,
  map = 15,
  free = 16,
  ["free-jump"] = 158,
  static = 150,
  weapon = 149,
  ["weapon-target"] = 135,
  traffic = 11,
}

---Views that support cycling to a named unit via View All (26) + repeat view command.
---@type table<string, boolean>
local UNIT_CAMERA_VIEWS = {
  external = true,
  ground = true,
  ship = true,
  static = true,
}

---Views that use the F11 free-world camera pose controller.
---@type table<string, boolean>
local FREE_CAMERA_VIEWS = {
  free = true,
  ["free-jump"] = true,
}

---Rejects non-numbers, NaN and infinities before calling the camera API.
---@param value any Candidate numeric component.
---@return boolean finite Whether the value is a finite number.
local function camera_finite(value)
  return type(value) == "number" and value == value and value > -math.huge and value < math.huge
end

---Copies a validated world vector so request tables cannot mutate the hold.
---@param value any Candidate vector.
---@param name string Argument name for validation errors.
---@return DcsctlCameraVector vector Validated copy.
local function camera_vector(value, name)
  assert(type(value) == "table" and camera_finite(value.x) and camera_finite(value.y)
    and camera_finite(value.z), name .. " must contain finite x, y and z numbers")
  return { x = value.x, y = value.y, z = value.z }
end

---Normalises without overflowing the squared length of large finite vectors.
---@param vector DcsctlCameraVector Nonzero direction.
---@return DcsctlCameraVector unit Normalised direction.
local function camera_unit(vector)
  local scale = math.max(math.abs(vector.x), math.abs(vector.y), math.abs(vector.z))
  assert(scale > 0, "look direction must be nonzero")
  local x, y, z = vector.x / scale, vector.y / scale, vector.z / scale
  local length = math.sqrt(x * x + y * y + z * z)
  return { x = x / length, y = y / length, z = z / length }
end

---Requires the rendered GUI Export API; dedicated/headless processes cannot place a camera.
---@return DcsctlCameraExport api Camera functions in this GUI state.
local function camera_api()
  local api = rawget(_G, "Export")
  local dedicated = rawget(rawget(_G, "DCS") or {}, "isDedicatedServer")
  assert(not (type(dedicated) == "function" and dedicated())
    and type(api) == "table" and type(api.LoSetCameraPosition) == "function"
    and type(api.LoGetCameraPosition) == "function" and type(api.LoSetCommand) == "function",
    "camera requires a rendered client with the Export camera API; dedicated servers are unsupported")
  return api
end

---Applies a held pose without disturbing the current zoom; errors cancel the hold.
---@param pose DcsctlCameraPose Desired camera transform.
---@return nil
local function camera_apply(pose)
  local api = camera_api()
  api.LoSetCameraPosition(pose)
end

---Sets and holds an upright F11 camera using a look-at target or forward vector.
---@param args table Position and exactly one of target/forward.
---@return DcsctlCameraPose pose Camera transform read back after applying the request.
handlers["camera.set"] = function(args)
  local api = camera_api()
  local position = camera_vector(args.position, "position")
  assert((args.target ~= nil) ~= (args.forward ~= nil), "provide exactly one of target or forward")
  local direction
  if args.target ~= nil then
    local target = camera_vector(args.target, "target")
    direction = camera_vector({ x = target.x - position.x, y = target.y - position.y,
      z = target.z - position.z }, "look direction")
  else
    direction = camera_vector(args.forward, "forward")
  end
  assert(direction.x ~= 0 or direction.z ~= 0, "look direction must be nonzero and not straight up/down")
  assert(args.zoom == nil, "zoom is unsupported; use zoom_steps")
  local forward = camera_unit(direction)
  -- Scale horizontal components independently to preserve almost-vertical directions.
  local right = camera_unit({ x = -direction.z, y = 0, z = direction.x })
  local up = { x = right.y * forward.z - right.z * forward.y,
    y = right.z * forward.x - right.x * forward.z,
    z = right.x * forward.y - right.y * forward.x }
  local pose = { x = forward, y = up, z = right, p = position }
  local starting = camera_hold == nil
  camera_hold = nil
  if starting then api.LoSetCommand(158) end
  camera_apply(pose)
  local result = api.LoGetCameraPosition()
  assert(type(result) == "table", "camera pose unavailable; load a rendered mission first")
  camera_hold = pose
  camera_view = "free-jump"
  return result
end

---Reads the current transform without moving the camera.
---@return table result Current pose, hold state, and last-set view name.
handlers["camera.get"] = function()
  local pose = camera_api().LoGetCameraPosition()
  assert(type(pose) == "table", "camera pose unavailable; load a rendered mission first")
  return { pose = pose, holding = camera_hold ~= nil, view = camera_view }
end

---Pending paced zoom operation; the socket pump owns its lifetime and final reply.
---@class DcsctlZoomJob
---@field zoom_job boolean Internal deferred-reply marker.
---@field remaining integer Zoom-in commands still to send.
---@field reset boolean Whether default zoom must be sent before the steps.
---@field steps integer Requested count retained for diagnostics.
---@field next_at number LuaSocket wall-clock time of the next input.
---@field pose DcsctlCameraPose Pose read back at the start of the hold.
---@field api DcsctlCameraExport Camera API retained for unconditional stop input.

---Whether a paced zoom or camera view/move job currently owns camera inputs.
---@type boolean
local zoom_active = false

---Pending paced camera view or move operation; the socket pump owns its lifetime.
---@class DcsctlCameraJob
---@field camera_job boolean Internal deferred-reply marker.
---@field kind "view"|"view_unit"|"move" Kind of paced operation.
---@field api DcsctlCameraExport Camera API retained for commands and cleanup.
---@field next_at number LuaSocket wall-clock time of the next step.
---@field last_tick integer Last dcsctl.ticks processed so dual frame sources never double-step.
---@field allow_paused boolean? True when paused execution is allowed (F11 move without zoom).
---@field is_f11 boolean? True for F11 free-camera moves (read back after 1 frame).
---@field f11_fwd DcsctlCameraVector? F11 target forward vector for distance projection.
---@field orbit_mode boolean? True for orbit views (+yaw = orbit right, +pitch = orbit up).
---@field view string? Target view name for view jobs.
---@field command integer? Target view command ID.
---@field before DcsctlCameraPose? Initial pose before the operation.
---@field unit string? Target unit name for unit cycling.
---@field steps integer? Cycle steps sent so far.
---@field max_steps integer? Upper bound on cycle steps before failing.
---@field first_unit string? Nearest unit seen on the first cycle frame.
---@field saw_other boolean? Whether another unit was seen during cycling.
---@field view_deadline number? Wall-clock deadline to wait for a view pose transition.
---@field phase "readback"|"yaw"|"pitch"|"distance"|"zoom"? Active move phase.
---@field yaw_target number? Requested yaw delta in degrees.
---@field pitch_target number? Requested pitch delta in degrees.
---@field distance_target number? Requested distance delta in metres.
---@field target_unit_id any? World object ID for unit-view distance tracking.
---@field target_unit_pos DcsctlCameraVector? Fallback unit position for unit-view distance tracking.
---@field prev_dist number? Previous camera-to-unit distance in metres.
---@field distance_progress_at number? Wall time of last measurable radial progress.
---@field distance_clamped boolean? True if radial progress stalled before reaching the target.
---@field zoom_remaining integer? Remaining zoom steps.
---@field zoom_sent integer? Signed zoom step commands actually sent.
---@field zoom_cmd integer? Zoom step command ID.
---@field zoom_stop integer? Zoom stop command ID.
---@field zoom_steps integer? Requested signed zoom steps.
---@field prev_angle number? Previous yaw or pitch angle in degrees.
---@field accumulated number? Accumulated yaw, pitch, or distance delta.
---@field applied_yaw number? Achieved yaw delta in degrees.
---@field applied_pitch number? Achieved pitch delta in degrees.
---@field applied_distance number? Achieved distance delta in metres.
---@field deadline number? Wall-clock deadline for the current closed-loop phase.
---@field active_stop integer? Stop command ID to send unconditionally on exit/error.
---@field active_stop_val number? Optional value argument for the stop command (e.g. 0 for axes).

---Wraps an angle in degrees to (-180, 180].
---@param deg number Angle in degrees.
---@return number wrapped Wrapped angle in (-180, 180].
local function camera_wrap_deg(deg)
  local d = (deg + 180) % 360 - 180
  if d == -180 then return 180 end
  return d
end

---Extracts yaw (0 = +x north, +90 = +z east) and pitch (degrees) from a forward vector.
---@param forward DcsctlCameraVector Forward direction vector.
---@return number yaw Yaw in degrees.
---@return number pitch Pitch in degrees.
local function camera_yaw_pitch(forward)
  local u = camera_unit(forward)
  local pitch = math.deg(math.asin(math.max(-1, math.min(1, u.y))))
  local yaw = math.deg(math.atan2(u.z, u.x))
  return yaw, pitch
end

---Builds an upright camera pose from position, yaw (deg), and pitch (deg, clamped to [-89, 89]).
---@param position DcsctlCameraVector World position in metres.
---@param yaw_deg number Yaw in degrees (0 = north, +90 = east).
---@param pitch_deg number Pitch in degrees (+ = up).
---@return DcsctlCameraPose pose Upright camera transform.
local function camera_pose_from_angles(position, yaw_deg, pitch_deg)
  local clamped_pitch = math.max(-89.0, math.min(89.0, pitch_deg))
  local yaw_rad = math.rad(yaw_deg)
  local pitch_rad = math.rad(clamped_pitch)
  local cos_p = math.cos(pitch_rad)
  local fwd = {
    x = cos_p * math.cos(yaw_rad),
    y = math.sin(pitch_rad),
    z = cos_p * math.sin(yaw_rad),
  }
  local right = camera_unit({ x = -fwd.z, y = 0, z = fwd.x })
  local up = {
    x = right.y * fwd.z - right.z * fwd.y,
    y = right.z * fwd.x - right.x * fwd.z,
    z = right.x * fwd.y - right.y * fwd.x,
  }
  return { x = fwd, y = up, z = right, p = { x = position.x, y = position.y, z = position.z } }
end

---Euclidean distance between two 3D vectors.
---@param a DcsctlCameraVector First vector.
---@param b DcsctlCameraVector Second vector.
---@return number dist Distance in metres.
local function camera_dist(a, b)
  local dx = a.x - b.x
  local dy = a.y - b.y
  local dz = a.z - b.z
  return math.sqrt(dx * dx + dy * dy + dz * dz)
end

---Returns whether two poses differ meaningfully in position or orientation.
---@param a DcsctlCameraPose? First pose.
---@param b DcsctlCameraPose? Second pose.
---@return boolean differed True if position moved > 1 mm or orientation changed > 0.05 deg.
local function camera_poses_differ(a, b)
  if type(a) ~= "table" or type(b) ~= "table" then return type(a) ~= type(b) end
  if camera_dist(a.p, b.p) > 1e-3 then return true end
  local yaw_a, pitch_a = camera_yaw_pitch(a.x)
  local yaw_b, pitch_b = camera_yaw_pitch(b.x)
  return math.abs(camera_wrap_deg(yaw_a - yaw_b)) > 0.05 or math.abs(pitch_a - pitch_b) > 0.05
end

---Returns the unit display name for a LoGetWorldObjects entry.
---@param obj table World object entry.
---@return string? name UnitName or Name if present.
local function camera_object_name(obj)
  if type(obj.UnitName) == "string" and obj.UnitName ~= "" then return obj.UnitName end
  if type(obj.Name) == "string" and obj.Name ~= "" then return obj.Name end
  return nil
end

---Queries LoGetWorldObjects("units") and returns total count and whether unit_name exists.
---@param api DcsctlCameraExport Camera API table.
---@param unit_name string Target unit name.
---@return boolean found Whether unit_name exists.
---@return integer count Total world units returned.
local function camera_find_unit(api, unit_name)
  local getter = rawget(api, "LoGetWorldObjects")
  local objs = type(getter) == "function" and getter("units") or {}
  local count = 0
  local found = false
  for _, obj in pairs(objs) do
    if type(obj) == "table" and type(obj.Position) == "table" then
      count = count + 1
      if camera_object_name(obj) == unit_name then
        found = true
      end
    end
  end
  return found, count
end

---Finds the nearest unit entry in LoGetWorldObjects("units") to the given world position.
---@param api DcsctlCameraExport Camera API table.
---@param pos DcsctlCameraVector Camera world position.
---@return string? name Nearest unit name, or nil if no units exist.
---@return any id World object ID of the nearest unit.
---@return number dist Distance in metres to the nearest unit.
---@return DcsctlCameraVector? unit_pos Position of the nearest unit.
local function camera_nearest_unit(api, pos)
  local getter = rawget(api, "LoGetWorldObjects")
  local objs = type(getter) == "function" and getter("units") or {}
  local best_id, best_name, best_dist, best_pos = nil, nil, math.huge, nil
  for id, obj in pairs(objs) do
    if type(obj) == "table" and type(obj.Position) == "table" then
      local name = camera_object_name(obj)
      if name then
        local d = camera_dist(pos, obj.Position)
        if d < best_dist then
          best_dist = d
          best_name = name
          best_id = id
          best_pos = obj.Position
        end
      end
    end
  end
  return best_name, best_id, best_dist, best_pos
end

---Reads the current world position of a specific unit ID from LoGetWorldObjects("units").
---@param api DcsctlCameraExport Camera API table.
---@param unit_id any World object ID.
---@return DcsctlCameraVector? pos Current unit position, or nil if unavailable.
local function camera_unit_pos(api, unit_id)
  if unit_id == nil then return nil end
  local getter = rawget(api, "LoGetWorldObjects")
  local objs = type(getter) == "function" and getter("units") or {}
  local obj = objs[unit_id]
  if type(obj) == "table" and type(obj.Position) == "table" then
    return obj.Position
  end
  return nil
end

---Switches the rendered client to a named DCS view, optionally cycling to a named unit.
---@param args table View name and optional unit name.
---@return DcsctlCameraJob job Deferred view job advanced by the socket pump.
handlers["camera.view"] = function(args)
  local api = camera_api()
  assert(not zoom_active, "another camera operation is in progress")
  assert(type(args.view) == "string" and CAMERA_VIEWS[args.view] ~= nil,
    "unknown camera view: " .. tostring(args.view))
  local view = args.view
  local cmd = CAMERA_VIEWS[view]
  local unit = args.unit
  if unit ~= nil then
    assert(UNIT_CAMERA_VIEWS[view], "unit selection is only supported for external, ground, ship, and static views")
    assert(type(unit) == "string" and unit ~= "", "unit must be a non-empty string")
  end
  assert(dcsctl.state == "in_mission", "camera.view requires a running mission")
  assert(not DCS.getPause(), "camera.view requires an unpaused mission")
  local max_steps = 1
  if unit ~= nil then
    local found, count = camera_find_unit(api, unit)
    assert(found, "unknown unit: " .. unit)
    max_steps = math.max(count, 1) + 2
  end
  local before = api.LoGetCameraPosition()
  camera_hold = nil
  zoom_active = true
  if unit ~= nil then
    api.LoSetCommand(26)
    api.LoSetCommand(cmd)
    return {
      camera_job = true,
      kind = "view_unit",
      api = api,
      view = view,
      command = cmd,
      unit = unit,
      steps = 0,
      max_steps = max_steps,
      next_at = socket.gettime() + 0.04,
      last_tick = dcsctl.ticks,
    }
  end
  api.LoSetCommand(cmd)
  local now = socket.gettime()
  return {
    camera_job = true,
    kind = "view",
    api = api,
    view = view,
    command = cmd,
    before = before,
    view_deadline = now + (view == "map" and 1.0 or 0.35),
    next_at = now + (view == "map" and 0.25 or 0.04),
    last_tick = dcsctl.ticks,
  }
end

---Selects the zoom command pair (start, stop) for the current view and sign.
---@param view string? Last-set view name.
---@param steps integer Signed zoom steps (nonzero).
---@return integer start_cmd LoSetCommand ID to step zoom.
---@return integer stop_cmd LoSetCommand ID to stop zoom.
local function camera_zoom_commands(view, steps)
  if view == "cockpit" then
    if steps > 0 then return 39, 289 end
    return 40, 290
  end
  if steps > 0 then return 334, 335 end
  return 336, 337
end

---Sends the stop command for an active closed-loop move phase if one is set.
---@param job DcsctlCameraJob Active camera job.
---@return boolean ok Whether the stop command succeeded.
---@return any err Error if the stop command failed.
local function stop_camera_axis(job)
  if job.active_stop == nil then return true, nil end
  local cmd, val = job.active_stop, job.active_stop_val
  job.active_stop = nil
  job.active_stop_val = nil
  if val ~= nil then
    return pcall(job.api.LoSetCommand, cmd, val)
  end
  return pcall(job.api.LoSetCommand, cmd)
end

---Computes a proportional analog axis command magnitude for closed-loop distance (2009).
---@param remaining number Remaining distance magnitude in metres.
---@param radius number Current orbit radius in metres; zoom gain scales with radius.
---@return number mag Conservative displacement impulse, reduced near the target.
local function camera_dist_mag(remaining, radius)
  -- The 134.0 m/unit probe was at a roughly 12 m radius, not a constant gain.
  return math.min(0.005, remaining / math.max(134.0, radius * 12.0) * 0.5)
end

---Starts the next requested move phase ("yaw", "pitch", "distance", "zoom") or returns false if none remain.
---@param job DcsctlCameraJob Active move job.
---@param next_phase "yaw"|"pitch"|"distance"|"zoom" Candidate phase to check and start.
---@param curr DcsctlCameraPose Current camera pose.
---@param now number Current wall-clock time.
---@return boolean started True if a phase was started, false if all phases are complete.
local function start_move_phase(job, next_phase, curr, now)
  if next_phase == "yaw" then
    if job.yaw_target ~= 0 then
      local y = camera_yaw_pitch(curr.x)
      job.phase = "yaw"
      job.prev_angle = y
      job.accumulated = 0
      job.deadline = now + math.max(15.0, math.abs(job.yaw_target) * 0.2 + 5.0)
      job.api.LoSetCommand(job.yaw_target > 0 and 33 or 32)
      job.active_stop = 214
      job.active_stop_val = nil
      job.next_at = now + 0.03
      return true
    end
    next_phase = "pitch"
  end
  if next_phase == "pitch" then
    if job.pitch_target ~= 0 then
      local _, p = camera_yaw_pitch(curr.x)
      job.phase = "pitch"
      job.prev_angle = p
      job.accumulated = 0
      job.deadline = now + math.max(15.0, math.abs(job.pitch_target) * 0.25 + 5.0)
      if job.orbit_mode then
        -- Mouse axes are displacement impulses, not held rates (720 degrees per unit).
        job.api.LoSetCommand(2008, -math.max(-0.005, math.min(0.005, job.pitch_target / 720)))
        job.active_stop = 2008
        job.active_stop_val = 0
      else
        job.api.LoSetCommand(job.pitch_target > 0 and 34 or 35)
        job.active_stop = 214
        job.active_stop_val = nil
      end
      job.next_at = now + 0.03
      return true
    end
    next_phase = "distance"
  end
  if next_phase == "distance" then
    local distance_target = job.distance_target or 0
    if distance_target ~= 0 then
      local upos = assert(camera_unit_pos(job.api, job.target_unit_id) or job.target_unit_pos,
        "unit position unavailable for distance move")
      local start_dist = camera_dist(curr.p, upos)
      job.phase = "distance"
      job.prev_dist = start_dist
      job.distance_progress_at = now
      job.accumulated = 0
      job.deadline = now + math.max(15.0, math.abs(distance_target) * 0.5 + 10.0)
      local mag = camera_dist_mag(math.abs(distance_target), start_dist)
      job.api.LoSetCommand(2009, distance_target > 0 and mag or -mag)
      job.active_stop = 2009
      job.active_stop_val = 0
      job.next_at = now + 0.03
      return true
    end
    next_phase = "zoom"
  end
  if next_phase == "zoom" and job.zoom_remaining > 0 then
    job.phase = "zoom"
    job.active_stop = job.zoom_stop
    job.active_stop_val = nil
    job.next_at = now + 0.04
    return true
  end
  return false
end

---Moves the camera relative to its current pose (F11 deferred 1-frame read-back, or closed-loop in unit views).
---@param args table Optional yaw (deg), pitch (deg), zoom (signed steps), distance (metres).
---@return DcsctlCameraJob job Deferred move job advanced by the socket pump.
handlers["camera.move"] = function(args)
  local api = camera_api()
  assert(not zoom_active, "another camera operation is in progress")
  local yaw = args.yaw ~= nil and args.yaw or 0
  local pitch = args.pitch ~= nil and args.pitch or 0
  local distance = args.distance ~= nil and args.distance or 0
  local zoom = args.zoom ~= nil and args.zoom or 0
  assert(camera_finite(yaw), "yaw must be a finite number")
  assert(camera_finite(pitch), "pitch must be a finite number")
  assert(camera_finite(distance), "distance must be a finite number")
  assert(camera_finite(zoom) and zoom % 1 == 0 and zoom >= -100 and zoom <= 100,
    "zoom must be an integer in -100..100")

  local is_f11 = camera_hold ~= nil or FREE_CAMERA_VIEWS[camera_view] == true
  if not is_f11 then
    assert(dcsctl.state == "in_mission", "camera.move requires a running mission")
    assert(not DCS.getPause(), "camera.move requires an unpaused mission")
  elseif zoom ~= 0 then
    assert(dcsctl.state == "in_mission", "zoom requires a running mission")
    assert(not DCS.getPause(), "zoom requires an unpaused mission")
  end

  local before = api.LoGetCameraPosition()
  assert(type(before) == "table", "camera pose unavailable; load a rendered mission first")

  if is_f11 then
    local yaw0, pitch0 = camera_yaw_pitch(before.x)
    local new_pose = camera_pose_from_angles(before.p, yaw0 + yaw, pitch0 + pitch)
    new_pose.p = {
      x = before.p.x - distance * new_pose.x.x,
      y = before.p.y - distance * new_pose.x.y,
      z = before.p.z - distance * new_pose.x.z,
    }
    if camera_hold ~= nil then
      camera_hold = new_pose
    end
    camera_apply(new_pose)
    local zoom_cmd, zoom_stop = 0, 0
    if zoom ~= 0 then
      zoom_cmd, zoom_stop = camera_zoom_commands(camera_view, zoom)
    end
    zoom_active = true
    return {
      camera_job = true,
      kind = "move",
      api = api,
      is_f11 = true,
      f11_fwd = new_pose.x,
      allow_paused = (zoom == 0),
      phase = zoom ~= 0 and "zoom" or "readback",
      before = before,
      zoom_steps = zoom,
      zoom_remaining = math.abs(zoom),
      zoom_sent = 0,
      zoom_cmd = zoom_cmd,
      zoom_stop = zoom_stop,
      active_stop = zoom ~= 0 and zoom_stop or nil,
      next_at = socket.gettime() + 0.04,
      last_tick = dcsctl.ticks,
    }
  end

  local target_unit_id, target_unit_pos
  if distance ~= 0 then
    assert(camera_view ~= "cockpit" and camera_view ~= "static",
      "distance move is only supported in F11 free camera or unit orbit views (external, ground, ship)")
    local _, uid, udist, upos = camera_nearest_unit(api, before.p)
    assert(uid ~= nil and upos ~= nil and udist <= 1000,
      "distance move requires a nearby unit in LoGetWorldObjects(\"units\") or F11 free camera")
    target_unit_id = uid
    target_unit_pos = upos
  end

  local zoom_cmd, zoom_stop = 0, 0
  if zoom ~= 0 then
    zoom_cmd, zoom_stop = camera_zoom_commands(camera_view, zoom)
  end
  local job = {
    camera_job = true,
    kind = "move",
    api = api,
    orbit_mode = (camera_view ~= "cockpit"),
    before = before,
    yaw_target = yaw,
    pitch_target = pitch,
    distance_target = distance,
    target_unit_id = target_unit_id,
    target_unit_pos = target_unit_pos,
    applied_yaw = 0,
    applied_pitch = 0,
    applied_distance = 0,
    zoom_steps = zoom,
    zoom_remaining = math.abs(zoom),
    zoom_sent = 0,
    zoom_cmd = zoom_cmd,
    zoom_stop = zoom_stop,
    next_at = socket.gettime() + 0.03,
    last_tick = dcsctl.ticks,
  }
  if not start_move_phase(job, "yaw", before, socket.gettime()) then
    job.phase = "readback"
  end
  zoom_active = true
  return job
end

---Validates zoom before moving the camera, then starts a deferred external zoom sequence.
---@param args table Camera pose arguments plus integer zoom_steps in 0..100.
---@return DcsctlZoomJob job Work advanced by the socket pump without sleeping in GameGUI.
handlers["camera.zoom"] = function(args)
  local api = camera_api()
  assert(not zoom_active, "another zoom request is in progress")
  assert(camera_finite(args.zoom_steps) and args.zoom_steps % 1 == 0
    and args.zoom_steps >= 0 and args.zoom_steps <= 100, "zoom_steps must be an integer in 0..100")
  assert(not DCS.getPause(), "zoom_steps requires an unpaused mission; camera unchanged")
  assert(dcsctl.state == "in_mission", "zoom_steps requires a running mission")
  local pose = handlers["camera.set"](args)
  zoom_active = true
  return { api = api, zoom_job = true, reset = true, remaining = args.zoom_steps, steps = args.zoom_steps,
    next_at = socket.gettime() + 0.25, pose = pose }
end

---Releases the pose hold and resets external zoom when running; paused views retain zoom.
---@return table result Hold state and whether paused DCS prevented the zoom reset.
handlers["camera.release"] = function()
  local api = camera_api()
  camera_hold = nil
  local paused = DCS.getPause()
  if not paused and dcsctl.state == "in_mission" then api.LoSetCommand(338) end
  return { holding = false, paused = paused, zoom_reset = not paused and dcsctl.state == "in_mission" }
end

---Liveness check.
---@return string pong Always "pong".
handlers["ping"] = function()
  return "pong"
end

--- Call fn() and return its result, or nil if it errors / is absent. Lets the
--- status verb work at the lobby, where several DCS.* getters have no sim to
--- query and may raise.
---@param fn function? Getter to call.
---@return any value Its result, or nil if it is absent or raises.
local function safe(fn)
  if type(fn) ~= "function" then return nil end
  local ok, v = pcall(fn)
  if ok then return v end
  return nil
end

---Explains why joining would replace an active session; permits only proved post-disconnect mission remnants.
---@return string? reason Refusal text, or nil when the client can request a join.
local function join_refusal()
  if safe(DCS.isDedicatedServer) then return "client join requires a rendered client" end
  if dcsctl.joining then return "a join is already in progress" end
  local player_id = safe(net.get_my_player_id)
  if type(player_id) == "number" and player_id > 0 then
    return "client is already connected; disconnect first"
  end
  local mission = safe(DCS.getMissionName)
  local filename = safe(DCS.getMissionFilename)
  if not dcsctl.disconnect_observed
      and ((type(mission) == "string" and mission ~= "")
        or (type(filename) == "string" and filename ~= "")) then
    return "a mission is already loaded"
  end
  return nil
end

--------------------------------------------------------------------------------
-- Single-player time scale (model time acceleration)
--
---Proven live on DCS 2.9.31: LoSetCommand 53 moves one rung up the
-- ladder below, 191 one rung down, 246 jumps to 1x. Several commands in one frame stack, and the new value reads
-- back on the next frame. While paused the commands are neither applied nor visible but queue until unpause, so
-- setting is refused while paused. DCS showed no ceiling up to 17400x; dcsctl stops at TIME_SCALE_MAX.
--------------------------------------------------------------------------------

---Largest multiplier dcsctl sets; DCS itself goes higher but frames become very slow.
---@type number
local TIME_SCALE_MAX = 1000

---Most step commands sent in one frame before the read-back is confirmed.
---@type integer
local TIME_SCALE_BATCH = 64

---Most step commands one time.set may send in total.
---@type integer
local TIME_SCALE_MAX_STEPS = 128

---Seconds one time.set may run before it fails (the client waits 30 s).
---@type number
local TIME_SCALE_DEADLINE = 20

---Seconds of rendered frames a sent batch may go unconfirmed before the job fails.
---@type number
local TIME_SCALE_CONFIRM = 2

---Supported multipliers in DCS's own rung order: 1/64 .. 1/2, 1, 2 .. 20, 30 .. 100, 200 .. TIME_SCALE_MAX.
---@type number[]
local TIME_SCALE_LADDER = {}
for k = 6, 1, -1 do TIME_SCALE_LADDER[#TIME_SCALE_LADDER + 1] = 1 / 2 ^ k end
for v = 1, 20 do TIME_SCALE_LADDER[#TIME_SCALE_LADDER + 1] = v end
for v = 30, 100, 10 do TIME_SCALE_LADDER[#TIME_SCALE_LADDER + 1] = v end
for v = 200, TIME_SCALE_MAX, 100 do TIME_SCALE_LADDER[#TIME_SCALE_LADDER + 1] = v end

---Human-readable list of supported multipliers for validation errors.
---@type string
local TIME_SCALE_SUPPORTED = "0.015625, 0.03125, 0.0625, 0.125, 0.25, 0.5, 1, 2-20 (step 1), 30-100 (step 10), 200-"
  .. tostring(TIME_SCALE_MAX) .. " (step 100)"

---Whether two multipliers are equal within read-back tolerance.
---@param a number First multiplier.
---@param b number Second multiplier.
---@return boolean same True when |a - b| <= 1e-6.
local function time_scale_same(a, b)
  return math.abs(a - b) <= 1e-6
end

---Finds a multiplier's rung in TIME_SCALE_LADDER.
---@param value number Multiplier.
---@return integer? index Rung index, or nil when the value is not a supported rung.
local function time_scale_index(value)
  for i, rung in ipairs(TIME_SCALE_LADDER) do
    if time_scale_same(rung, value) then return i end
  end
  return nil
end

---Rendered single-player Export API for model time acceleration.
---@class DcsctlTimeExport
---@field LoSetCommand fun(command: integer, value: number?) Sends an input command (53, 191, 246).
---@field LoGetModelTimeAcceleration fun(): number Reads the current model time multiplier.

---Explains why the time scale cannot be read or changed here.
---@return string? reason Refusal text, or nil in a loaded single-player mission on a rendered client.
local function time_scale_refusal()
  if safe(DCS.isDedicatedServer) then return "time_scale requires a single-player client" end
  if safe(DCS.isMultiplayer) then
    return "time_scale requires single player; multiplayer sessions cannot change time acceleration"
  end
  local api = rawget(_G, "Export")
  if type(api) ~= "table" or type(api.LoSetCommand) ~= "function"
      or type(api.LoGetModelTimeAcceleration) ~= "function" then
    return "time_scale requires a rendered client"
  end
  if dcsctl.state ~= "in_mission" and dcsctl.state ~= "paused" then
    return "time_scale requires a loaded single-player mission"
  end
  return nil
end

---Reads the current multiplier when time_scale_refusal allows it.
---@return number? scale Current multiplier, or nil when unreadable here.
local function time_scale_read()
  if time_scale_refusal() then return nil end
  local value = safe(rawget(_G, "Export").LoGetModelTimeAcceleration)
  if type(value) == "number" then return value end
  return nil
end

---Mission, pause and player state plus the hook's own health.
---@return table status Mission, pause, model time, local player unit, network and hook health.
handlers["status"] = function()
  local players = safe(net.get_player_list) or {}
  return {
    mission = safe(DCS.getMissionName),
    mission_filename = safe(DCS.getMissionFilename),
    paused = safe(DCS.getPause),
    model_time = safe(DCS.getModelTime),
    real_time = safe(DCS.getRealTime),
    player_count = #players,
    multiplayer = safe(DCS.isMultiplayer),
    server = safe(DCS.isServer),
    my_player_id = safe(net.get_my_player_id),
    player_unit = safe(rawget(DCS, "getPlayerUnit")),
    mission_loaded = dcsctl.mission_loaded,
    join_id = dcsctl.join_id,
    disconnect_observed = dcsctl.disconnect_observed,
    ready_to_join = join_refusal() == nil,
    joining = dcsctl.joining,
    last_disconnect = dcsctl.last_disconnect,
    dialogs_cleared = dcsctl.dialogs_cleared,
    time_scale = time_scale_read(),
    -- dcsctl hook health / lobby-time diagnostics
    state = dcsctl.state,
    tick_source = dcsctl.tick_source,
    ticks = dcsctl.ticks,
    since_last_tick = os.clock() - dcsctl.last_tick,
    event_seq = dcsctl.event_seq,
    boot_id = dcsctl.boot_id,
  }
end

---Appends a numbered event to the 64-entry ring; never raises.
---@param name string Event name.
---@param data table? Optional event payload.
---@return nil
local function emit_event(name, data)
  local ok, err = pcall(function()
    dcsctl.event_seq = dcsctl.event_seq + 1
    local ev = {
      seq = dcsctl.event_seq,
      name = name,
      t = socket.gettime(),
      model_time = safe(DCS.getModelTime),
      data = data,
    }
    dcsctl.events[#dcsctl.events + 1] = ev
    if #dcsctl.events > MAX_EVENTS then
      table.remove(dcsctl.events, 1)
    end
  end)
  if not ok then
    pcall(log_err, "emit_event failed (" .. tostring(name) .. "): " .. tostring(err))
  end
end

---Pending time.set operation; the socket pump owns its lifetime.
---@class DcsctlTimeJob
---@field time_job boolean Internal deferred-reply marker.
---@field api DcsctlTimeExport Export API retained for commands and read-back.
---@field target number Requested multiplier (a TIME_SCALE_LADDER rung).
---@field target_index integer Rung index of target.
---@field before number Multiplier read when the request arrived.
---@field steps_sent integer Step and reset commands sent so far.
---@field started number LuaSocket wall time when the request arrived.
---@field deadline number LuaSocket wall time after which the job fails.
---@field next_at number LuaSocket wall time of the earliest next step.
---@field last_tick integer Last dcsctl.ticks processed so dual frame sources never double-step.
---@field expected number? Multiplier the last batch should read back, nil when nothing is unconfirmed.
---@field confirm_deadline number? LuaSocket wall time by which expected must read back.

---Whether a time.set job currently owns the time acceleration inputs.
---@type boolean
local time_active = false

---Raises msg without a position prefix when cond is false, so replies carry the exact refusal text.
---@param cond any Condition that must hold.
---@param msg string Error text.
---@return nil
local function time_assert(cond, msg)
  if not cond then error(msg, 0) end
end

---Reads the current time multiplier, pause state and clocks in a loaded single-player mission.
---@return table result {time_scale, paused, model_time, real_time}.
handlers["time.get"] = function()
  local reason = time_scale_refusal()
  if reason then error(reason, 0) end
  local scale = time_scale_read()
  time_assert(type(scale) == "number", "time_scale is not readable")
  return {
    time_scale = scale,
    paused = safe(DCS.getPause) == true,
    model_time = safe(DCS.getModelTime),
    real_time = safe(DCS.getRealTime),
  }
end

---Validates a factor and starts a paced job that drives DCS to it; a factor already in effect answers at once.
---@param args table {factor = number}: a TIME_SCALE_LADDER rung.
---@return DcsctlTimeJob|table job Deferred job, or the immediate {before, time_scale, steps_sent, elapsed} reply.
handlers["time.set"] = function(args)
  local reason = time_scale_refusal()
  if reason then error(reason, 0) end
  time_assert(not time_active, "another time_scale operation is in progress")
  local factor = args.factor
  local valid = type(factor) == "number" and factor == factor and factor > 0 and factor < math.huge
  local index = valid and time_scale_index(factor) or nil
  if not index then
    error("unsupported time_scale factor " .. tostring(factor) .. "; supported: " .. TIME_SCALE_SUPPORTED, 0)
  end
  time_assert(dcsctl.state == "in_mission" and not safe(DCS.getPause), "setting time_scale requires an unpaused mission")
  local api = rawget(_G, "Export") --[[@as DcsctlTimeExport]]
  local before = api.LoGetModelTimeAcceleration()
  time_assert(type(before) == "number", "time_scale is not readable")
  if time_scale_same(before, factor) then
    return { before = before, time_scale = before, steps_sent = 0, elapsed = 0 }
  end
  local now = socket.gettime()
  time_active = true
  return {
    time_job = true,
    api = api,
    target = TIME_SCALE_LADDER[index],
    target_index = index,
    before = before,
    steps_sent = 0,
    started = now,
    deadline = now + TIME_SCALE_DEADLINE,
    next_at = now,
    last_tick = dcsctl.ticks,
  }
end

---Advances a time.set job by at most one real frame: confirms the last batch, then sends the next one.
---Crossing 1x (or reaching it) uses 246 first; otherwise up to TIME_SCALE_BATCH 53/191 inputs go in one frame.
---@param job DcsctlTimeJob Active time job.
---@return boolean done Whether the job reached its target.
---@return table? result {before, time_scale, steps_sent, elapsed} when done is true.
local function step_time_job(job)
  if dcsctl.ticks == job.last_tick then return false end
  local now = socket.gettime()
  if now < job.next_at then return false end
  job.last_tick = dcsctl.ticks
  time_assert(dcsctl.state == "in_mission" and not safe(DCS.getPause), "time_scale interrupted: mission stopped or paused")
  local cur = job.api.LoGetModelTimeAcceleration()
  time_assert(type(cur) == "number", "time_scale is not readable")
  if job.expected then
    if not time_scale_same(cur, job.expected) then
      if now >= (job.confirm_deadline or now) then
        error(string.format("time_scale read-back stalled at %s (expected %s after %d commands)",
          tostring(cur), tostring(job.expected), job.steps_sent), 0)
      end
      return false
    end
    job.expected = nil
  end
  if time_scale_same(cur, job.target) then
    return true, { before = job.before, time_scale = cur, steps_sent = job.steps_sent, elapsed = now - job.started }
  end
  if job.steps_sent >= TIME_SCALE_MAX_STEPS or now >= job.deadline then
    error(string.format("time_scale did not reach %s (at %s after %d commands)",
      tostring(job.target), tostring(cur), job.steps_sent), 0)
  end
  local index = time_scale_index(cur)
  if job.target == 1 or not index or (cur - 1) * (job.target - 1) < 0 then
    job.api.LoSetCommand(246)
    job.steps_sent = job.steps_sent + 1
    job.expected = 1
  else
    local delta = job.target_index - index
    local count = math.min(math.abs(delta), TIME_SCALE_BATCH)
    local command = delta > 0 and 53 or 191
    for _ = 1, count do job.api.LoSetCommand(command) end
    job.steps_sent = job.steps_sent + count
    job.expected = TIME_SCALE_LADDER[index + (delta > 0 and count or -count)]
  end
  job.confirm_deadline = now + TIME_SCALE_CONFIRM
  return false
end

---Checks the event ring for a gap or matching event newer than after_seq.
---@param until_set table<string, boolean> Event names to match.
---@param after_seq integer Sequence threshold.
---@return table? result Immediate wait reply, or nil when still waiting.
local function check_wait_job(until_set, after_seq)
  if #dcsctl.events > 0 and after_seq < dcsctl.events[1].seq - 1 then
    return {
      gap = true,
      oldest = dcsctl.events[1],
      oldest_seq = dcsctl.events[1].seq,
      seq = dcsctl.event_seq,
      boot_id = dcsctl.boot_id,
    }
  end
  for _, ev in ipairs(dcsctl.events) do
    if ev.seq > after_seq and until_set[ev.name] then
      return {
        matched = ev,
        seq = dcsctl.event_seq,
        boot_id = dcsctl.boot_id,
      }
    end
  end
  return nil
end

---Returns held events newer than args.after_seq (or all held events).
---@param args table {after_seq?: integer}
---@return table result {seq, boot_id, events}
handlers["events"] = function(args)
  local after_seq = args.after_seq
  if after_seq ~= nil then
    assert(type(after_seq) == "number" and after_seq >= 0 and after_seq % 1 == 0,
      "after_seq must be a nonnegative integer")
  end
  local out = {}
  for _, ev in ipairs(dcsctl.events) do
    if after_seq == nil or ev.seq > after_seq then
      out[#out + 1] = ev
    end
  end
  return {
    seq = dcsctl.event_seq,
    boot_id = dcsctl.boot_id,
    events = out,
  }
end

---Waits for a matching event newer than after_seq, up to timeout seconds (0 < t <= 600).
---@param args table {until: string[], after_seq?: integer, timeout?: number}
---@return table result Immediate match/gap reply, or deferred wait job.
handlers["wait"] = function(args)
  local names = args["until"]
  assert(type(names) == "table" and #names > 0, "until must be a nonempty list of event names")
  local until_set = {}
  for _, name in ipairs(names) do
    assert(type(name) == "string" and name ~= "", "event name must be a nonempty string")
    until_set[name] = true
  end
  local after_seq = args.after_seq
  if after_seq == nil then
    after_seq = dcsctl.event_seq
  else
    assert(type(after_seq) == "number" and after_seq >= 0 and after_seq % 1 == 0,
      "after_seq must be a nonnegative integer")
  end
  local timeout = args.timeout
  if timeout == nil then timeout = 30 end
  assert(type(timeout) == "number" and timeout > 0 and timeout <= 600,
    "timeout must be > 0 and <= 600")
  local immediate = check_wait_job(until_set, after_seq)
  if immediate then
    return immediate
  end
  return {
    wait_job = true,
    until_set = until_set,
    after_seq = after_seq,
    deadline = socket.gettime() + timeout,
  }
end

---Pauses the simulation.
--- Note: DCS.setPause() applies on the next frame, so DCS.getPause() read in the
--- same call still returns the old value. Report the requested state instead.
---@return table result {paused = true}
handlers["pause"] = function()
  DCS.setPause(true)
  return { paused = true }
end

---Resumes the simulation (applies on the next frame).
---@return table result {paused = false}
handlers["unpause"] = function()
  DCS.setPause(false)
  return { paused = false }
end

---The server's mission list.
---@return table list net.missionlist_get() result.
handlers["mission.list"] = function()
  return net.missionlist_get()
end

---Loads a mission file.
---@param args table {path}: full path of the .miz.
---@return table result {loaded}
handlers["mission.load"] = function(args)
  assert(args.path, "path required")
  local seq_before = dcsctl.event_seq
  return { loaded = net.load_mission(args.path), event_seq = seq_before, boot_id = dcsctl.boot_id }
end

---Starts a single-player mission from the main menu without restarting DCS.
---DCS.startMission is a no-op while a mission is already running; call it only
---from the lobby (simulator mode 1). A client launched with --mission exits on
---DCS.stopMission instead of returning there.
---@param args table {path}: full path of the .miz.
---@return table result {started, mode, mission, filename}
handlers["mission.start_sp"] = function(args)
  assert(type(args.path) == "string" and args.path ~= "", "path required")
  local mode = nil
  if DCS.getSimulatorMode then mode = DCS.getSimulatorMode() end
  local started = DCS.startMission(args.path)
  return {
    started = started,
    mode = mode,
    mission = DCS.getMissionName(),
    filename = DCS.getMissionFilename(),
  }
end

---Runs a mission of the list.
---@param args table {index}: 1-based index in the mission list.
---@return table result {loaded}
handlers["mission.run"] = function(args)
  assert(args.index, "index required")
  local seq_before = dcsctl.event_seq
  return { loaded = net.missionlist_run(args.index), event_seq = seq_before, boot_id = dcsctl.boot_id }
end

---Loads the next mission of the list.
---@return table result {loaded}
handlers["mission.next"] = function()
  local seq_before = dcsctl.event_seq
  return { loaded = net.load_next_mission(), event_seq = seq_before, boot_id = dcsctl.boot_id }
end

---Adds a mission to the list.
---@param args table {path}: full path of the .miz.
---@return table result {list}
handlers["mission.append"] = function(args)
  assert(args.path, "path required")
  return { list = net.missionlist_append(args.path) }
end

---Removes a mission from the list.
---@param args table {index}: 1-based index in the mission list.
---@return table result {list}
handlers["mission.delete"] = function(args)
  assert(args.index, "index required")
  return { list = net.missionlist_delete(args.index) }
end

---Connected players with name, ucid, side, slot, ping and address.
---@return table[] players One {id, name, ucid, side, slot, ping, ipaddr} per connected player.
handlers["players.list"] = function()
  local ids = net.get_player_list() or {}
  local out = {}
  for _, id in ipairs(ids) do
    out[#out + 1] = {
      id = id,
      name = pget(id, "name"),
      ucid = pget(id, "ucid"),
      side = pget(id, "side"),
      slot = pget(id, "slot"),
      ping = pget(id, "ping"),
      ipaddr = pget(id, "ipaddr"),
    }
  end
  return out
end

---Kicks a player.
---@param args table {id, message?}
---@return table result {kicked}
handlers["players.kick"] = function(args)
  assert(args.id, "id required")
  return { kicked = net.kick(args.id, args.message or "Kicked by dcsctl") }
end

---Joins a server from a rendered client's menu without evaluating remote Lua.
---@param args table {host: string, port: integer, password: string?} Server address and optional password.
---@return table result Accepted request, DCS result code and join sequence for readiness polling.
handlers["client.join"] = function(args)
  local refusal = join_refusal()
  assert(not refusal, refusal)
  assert(type(args.host) == "string" and args.host ~= "", "host required")
  assert(type(args.port) == "number" and args.port >= 1 and args.port <= 65535 and args.port % 1 == 0, "invalid port")
  local start_client = rawget(net, "start_client")
  assert(type(start_client) == "function", "net.start_client unavailable; use the multiplayer UI")
  local seq_before = dcsctl.event_seq
  dcsctl.mission_loaded = false
  dcsctl.join_id = dcsctl.join_id + 1
  local code = start_client(args.host .. ":" .. tostring(args.port), args.password or "")
  assert(code == 0, "DCS rejected connection request: " .. tostring(code))
  -- Only an accepted request consumes the exception, so a rejected one can be retried. An accepted one is in
  -- progress until its simulation starts or a disconnect (wrong password, nothing listening) ends it.
  dcsctl.disconnect_observed = false
  dcsctl.joining = true
  return {
    requested = true,
    code = code,
    join_id = dcsctl.join_id,
    event_seq = seq_before,
    boot_id = dcsctl.boot_id,
  }
end

---Requests a local multiplayer disconnect; status polling must confirm the callback and readiness.
---@return table result Request acceptance and unchanged join sequence; not proof of disconnection.
handlers["client.leave"] = function()
  assert(not safe(DCS.isDedicatedServer), "client leave requires a client")
  local player_id = safe(net.get_my_player_id)
  assert(type(player_id) == "number" and player_id > 0 and safe(DCS.isMultiplayer), "client is not connected")
  assert(not safe(DCS.isServer), "client leave requires a client")
  local stop_network = rawget(net, "stop_network")
  assert(type(stop_network) == "function", "net.stop_network unavailable; use the multiplayer UI")
  local seq_before = dcsctl.event_seq
  stop_network()
  return {
    requested = true,
    join_id = dcsctl.join_id,
    event_seq = seq_before,
    boot_id = dcsctl.boot_id,
  }
end

---Moves one unambiguously identified player to a coalition/slot on the server.
---@param args table {player: integer|string, side: integer, slot: string} Exact player name or ID, coalition 0..2, slot ID (empty for spectator).
---@return table result {forced: boolean, player_id: integer, side: integer, slot: string} Accepted slot request.
handlers["players.force_slot"] = function(args)
  assert(DCS.isServer(), "force_slot requires a server")
  assert(type(args.side) == "number" and args.side >= 0 and args.side <= 2 and args.side % 1 == 0, "invalid coalition")
  assert(type(args.slot) == "string", "slot must be a string ID")
  local id
  for _, candidate in ipairs(net.get_player_list() or {}) do
    if candidate == args.player or pget(candidate, "name") == args.player then
      assert(id == nil, "player name is ambiguous; use a numeric ID")
      id = candidate
    end
  end
  assert(id, "player not found")
  local forced = net.force_player_slot(id, args.side, args.slot)
  assert(forced ~= false and forced ~= nil, "DCS rejected slot request")
  return { forced = true, player_id = id, side = args.side, slot = args.slot }
end

---Confirms a visible single-player role dialog in the GUI state.
---@param args table Request options with zero-based role_row.
---@return table result Selected row when a role dialog was visible.
handlers["mission.role_select"] = function(args)
  assert(not DCS.isMultiplayer(), "role selection requires single player")
  local role_row = args.role_row or 0
  assert(type(role_row) == "number" and role_row >= 0 and role_row % 1 == 0, "role_row must be a nonnegative integer")
  local chunk = "local c = package.loaded.ChoiceOfRoleDialog; if c and c.getVisible and c.getVisible() then c.selectRow(" .. role_row .. "); c.onChange_Start(); return 'selected' end return 'hidden'"
  local selection = net.dostring_in("gui", chunk)
  assert(selection == "selected" or selection == "hidden", "role dialog selection failed")
  return { role_row = selection == "selected" and role_row or nil }
end

---Spawns a connected MP player directly or invokes the single-player FLY callback in the GUI state, then unpauses.
---@return table result Spawn requested; the host verifies a unit and model-time progress.
handlers["mission.start"] = function()
  assert(not (DCS.isMultiplayer() and DCS.isServer()), "mission.start requires a rendered client")
  assert(safe(DCS.getMissionName), "no mission loaded")
  local seq_before = dcsctl.event_seq
  if DCS.isMultiplayer() then
    local spawn_player = rawget(net, "spawn_player")
    assert(type(spawn_player) == "function", "spawn_player API unavailable; use FLY in the UI")
    spawn_player()
  else
    local result = net.dostring_in("gui", "local b = package.loaded.BriefingDialog; if b and b.Fly_onChange then b.Fly_onChange() return 'ok' end return 'missing'")
    assert(result == "ok", "briefing API unavailable in GUI state; use FLY in the UI")
  end
  DCS.setPause(false)
  return { requested = true, event_seq = seq_before, boot_id = dcsctl.boot_id }
end

---Sends a chat message (to all unless args.all is false).
---@param args table {message, all?}
---@return table result {sent = true}
handlers["chat.send"] = function(args)
  assert(args.message, "message required")
  net.send_chat(args.message, args.all ~= false)
  return { sent = true }
end

---Stops the running mission.
---@return table result {stopped = true}
handlers["mission.stop"] = function()
  DCS.stopMission()
  return { stopped = true }
end

--------------------------------------------------------------------------------
-- lua.exec: run Lua in another DCS Lua state and return its results.
--
-- Default state "mission-env" is the mission's scripting environment (env,
-- world, trigger, MOOSE and the mission's own globals); any other value is a
-- net.dostring_in state name. The code is compiled there with loadstring under
-- `name` (so errors and tracebacks cite it), run under xpcall, and its return
-- values and print() output come back as JSON. Globals it sets persist, which
-- is what makes hot-reloading a script work. Needs the state listed in
-- net.allow_dostring_in (autoexec.cfg). Token-protected like every verb.
--
-- A step may send file instead of code: this (GUI) state reads it with io.open
-- and compiles it under "=<file name>", so a 5 MB framework never crosses the
-- socket and every traceback cites the file.
--------------------------------------------------------------------------------

--- Runs inside the target state; __SRC/__NAME are prepended as string literals.
---@type string
local EXEC_BODY = [==[
local __out = {}
local __print = print
print = function(...)
  local parts = {}
  for i = 1, select("#", ...) do parts[#parts + 1] = tostring((select(i, ...))) end
  __out[#__out + 1] = table.concat(parts, "\t")
end

local NAME_FIELDS = { "GroupName", "UnitName", "StaticName", "ZoneName", "AirbaseName", "ObjectName", "alias", "lid" }

--- Plain, JSON-safe copy: depth- and size-limited, cycles cut, MOOSE objects
--- summarized as { __class, __name } instead of dumped.
local function enc(v, depth, seen)
  local t = type(v)
  if t == "number" then
    if v ~= v or v == math.huge or v == -math.huge then return tostring(v) end
    return v
  elseif t == "string" then
    if #v > 20000 then return v:sub(1, 20000) .. "...(truncated)" end
    return v
  elseif t == "boolean" or t == "nil" then
    return v
  elseif t ~= "table" then
    return "<" .. tostring(v) .. ">"
  end
  if seen[v] then return "<cycle>" end
  local class = rawget(v, "ClassName")
  if type(class) == "string" then
    local name
    for _, f in ipairs(NAME_FIELDS) do
      if type(rawget(v, f)) == "string" then name = rawget(v, f) break end
    end
    return { __class = class, __name = name }
  end
  if depth >= 4 then return "<table>" end
  seen[v] = true
  local out, n, count = {}, #v, 0
  local isArray = n > 0
  for k in pairs(v) do
    if type(k) ~= "number" or k < 1 or k > n or k % 1 ~= 0 then isArray = false break end
  end
  for k, val in pairs(v) do
    count = count + 1
    if count > 200 then out[isArray and (#out + 1) or "..."] = "(more entries omitted)" break end
    if isArray then out[k] = enc(val, depth + 1, seen)
    else out[tostring(k)] = enc(val, depth + 1, seen) end
  end
  seen[v] = nil
  return out
end

local res
local fn, cerr = loadstring(__SRC, __NAME)
if not fn then
  res = { ok = false, phase = "compile", error = tostring(cerr) }
else
  local r = { xpcall(fn, function(e)
    local tb = (debug and debug.traceback) and debug.traceback("", 2) or nil
    return { error = tostring(e), traceback = tb }
  end) }
  if r[1] then
    local values = {}
    for i = 2, table.maxn(r) do values[#values + 1] = enc(r[i], 0, {}) end
    res = { ok = true, values = values, count = table.maxn(r) - 1 }
  else
    res = { ok = false, phase = "run", error = r[2].error, traceback = r[2].traceback }
  end
end
print = __print
res.output = __out

--- JSON by hand: net.lua2json exists in the GUI state but not in "scripting".
--- Input is enc()'s output: arrays keyed 1..n, other tables keyed by strings.
local function jstr(s)
  return '"' .. s:gsub('[%c"\\]', function(ch)
    local named = { ['"'] = '\\"', ['\\'] = '\\\\', ['\n'] = '\\n', ['\r'] = '\\r', ['\t'] = '\\t' }
    return named[ch] or string.format("\\u%04x", ch:byte())
  end) .. '"'
end
local function tojson(v)
  local t = type(v)
  if t == "nil" then return "null"
  elseif t == "boolean" then return tostring(v)
  elseif t == "number" then return string.format("%.14g", v)
  elseif t == "string" then return jstr(v)
  end
  local parts, n = {}, #v
  local isArray = n > 0 or next(v) == nil
  for k in pairs(v) do
    if type(k) ~= "number" then isArray = false break end
  end
  if isArray then
    for i = 1, table.maxn(v) do parts[#parts + 1] = tojson(v[i]) end
    return "[" .. table.concat(parts, ",") .. "]"
  end
  for k, val in pairs(v) do parts[#parts + 1] = jstr(tostring(k)) .. ":" .. tojson(val) end
  return "{" .. table.concat(parts, ",") .. "}"
end
local ok, json = pcall(tojson, res)
if ok then return json end
return '{"ok":false,"phase":"encode","error":' .. jstr(tostring(json)) .. '}'
]==]

--- The mission's own scripting environment (where DO SCRIPT triggers and MOOSE
--- run) is not any dostring_in state: dostring_in("mission") lands in a
--- server-side state whose a_do_script() forwards code into it, synchronously
--- but with no return value. So for "mission-env" the chunk pushes its JSON
--- back into this (GUI) state with its own net.dostring_in("gui", ...).
---@param chunk string Code that returns a JSON string.
---@return string json The JSON the chunk produced; raises if the mission environment did not answer.
local function exec_in_mission_env(chunk)
  net.dostring_in("gui", "DCSCTL_EXEC_RESULT = nil")
  local inner = "local function __run()\n" .. chunk .. "\nend\n"
    .. "local __json = __run()\n"
    .. 'net.dostring_in("gui", "DCSCTL_EXEC_RESULT = " .. string.format("%q", __json))\n'
  local ok, err = pcall(net.dostring_in, "mission", "a_do_script(" .. string.format("%q", inner) .. ")")
  if not ok then error("dostring_in(mission) failed: " .. tostring(err)) end
  local out = net.dostring_in("gui", "return DCSCTL_EXEC_RESULT")
  if type(out) ~= "string" or out == "" then
    error("the mission scripting environment did not answer (no mission running, or 'gui' missing from net.allow_dostring_in)")
  end
  return out
end

---Runs Lua in another DCS state and returns its values and print() output as JSON.
---@param args table {code?, file?, state?, name?}: exactly one of code/file; state defaults to
---  "mission-env", name to "=dcsctl-exec" (or "=<file name>" for a file step).
---@return table result {state, json}: json is decoded by the client.
handlers["lua.exec"] = function(args)
  local code, name = args.code, args.name
  if type(args.file) == "string" then
    assert(type(code) == "nil", "code and file are mutually exclusive")
    local chunk_file, open_error = io.open(args.file, "rb")
    if not chunk_file then
      error("cannot open " .. args.file .. ": " .. tostring(open_error))
    end
    code = chunk_file:read("*a")
    chunk_file:close()
    -- DCS refuses a leading UTF-8 BOM as a syntax error, so drop it.
    if code:sub(1, 3) == "\239\187\191" then code = code:sub(4) end
    if type(name) ~= "string" then
      name = "=" .. tostring(args.file):match("([^/\\]-)$")
    end
  end
  assert(type(code) == "string", "code required")
  local state = args.state or "mission-env"
  name = name or "=dcsctl-exec"
  local chunk = "local __SRC, __NAME = " .. string.format("%q", code) .. ", "
    .. string.format("%q", name) .. "\n" .. EXEC_BODY
  if state == "mission-env" then
    return { state = state, json = exec_in_mission_env(chunk) }
  end
  -- "gui-local": run in this hook's own (GUI) state without net.dostring_in, which a
  -- multiplayer client cannot use (it returns nil for every state, even with autoexec allow-lists).
  if state == "gui-local" then
    local f, err = loadstring(chunk, name)
    if not f then error("compile failed: " .. tostring(err)) end
    local okL, outL = pcall(f)
    if not okL then error("gui-local failed: " .. tostring(outL)) end
    return { state = state, json = outL }
  end
  local ok, out = pcall(net.dostring_in, state, chunk)
  if not ok then error("dostring_in(" .. state .. ") failed: " .. tostring(out)) end
  -- out is the JSON string built in the target state; the client decodes it.
  return { state = state, json = out }
end

---Exits the DCS process on the next frame (the reply is sent first).
---@return table result {shutdown = true}
handlers["shutdown"] = function()
  -- Reply is flushed by the caller before the process exits on the next frame.
  DCS.exitProcess()
  return { shutdown = true }
end

--------------------------------------------------------------------------------
-- Request handling
--------------------------------------------------------------------------------

---Sends one JSON reply line.
---@param client table LuaSocket TCP client.
---@param tbl table Reply table.
local function respond(client, tbl)
  client:send(encode(tbl) .. "\n")
end

---A request line from the dcsctl client.
---@class DcsctlRequest
---@field cmd string Verb, e.g. "status", "mission.load".
---@field token string? Shared secret (required when the hook has one).
---@field args table? Verb arguments.

---Authenticates and dispatches one request, and sends the reply.
---@param client table LuaSocket TCP client.
---@param line string One JSON request line.
---@return DcsctlZoomJob|DcsctlCameraJob|DcsctlWaitJob|DcsctlTimeJob? job Deferred work, otherwise reply already sent.
local function handle(client, line)
  local req = decode(line)
  if not req then
    return respond(client, { ok = false, error = "invalid json" })
  end
  if dcsctl.cfg.token ~= "" and req.token ~= dcsctl.cfg.token then
    return respond(client, { ok = false, error = "unauthorized" })
  end
  local fn = handlers[req.cmd]
  if not fn then
    return respond(client, { ok = false, error = "unknown cmd: " .. tostring(req.cmd) })
  end
  local ok, result = pcall(fn, req.args or {})
  if ok and type(result) == "table" and (result.zoom_job or result.camera_job or result.wait_job or result.time_job) then
    return result
  elseif ok then
    respond(client, { ok = true, result = result })
  else
    respond(client, { ok = false, error = tostring(result) })
  end
end

--------------------------------------------------------------------------------
-- Non-blocking socket pump
--------------------------------------------------------------------------------

---Builds the final result table for a completed camera.move job.
---@param job DcsctlCameraJob Completed move job.
---@return table result {before, after, applied} payload.
local function finish_move_job(job)
  local after = job.api.LoGetCameraPosition()
  assert(type(after) == "table", "camera pose unavailable")
  local applied_yaw = job.applied_yaw or 0
  local applied_pitch = job.applied_pitch or 0
  local applied_distance = job.applied_distance or 0
  if job.is_f11 and job.before then
    local yaw0, pitch0 = camera_yaw_pitch(job.before.x)
    local yaw1, pitch1 = camera_yaw_pitch(after.x)
    applied_yaw = camera_wrap_deg(yaw1 - yaw0)
    applied_pitch = pitch1 - pitch0
    local fwd = job.f11_fwd or after.x
    local dp = { x = after.p.x - job.before.p.x, y = after.p.y - job.before.p.y, z = after.p.z - job.before.p.z }
    applied_distance = -(dp.x * fwd.x + dp.y * fwd.y + dp.z * fwd.z)
  end
  return {
    before = job.before,
    after = after,
    applied = {
      yaw = applied_yaw,
      pitch = applied_pitch,
      distance = applied_distance,
      distance_clamped = job.distance_clamped or false,
      zoom_steps_sent = job.zoom_sent or 0,
      fov_readback = false,
    },
  }
end

---Advances a deferred camera.view or camera.move job by at most one real frame.
---@param job DcsctlCameraJob Active camera job.
---@return boolean done Whether the job finished (with or without error).
---@return table? result Result payload when done is true.
local function step_camera_job(job)
  if dcsctl.ticks == job.last_tick then return false end
  local now = socket.gettime()
  if now < job.next_at then return false end
  job.last_tick = dcsctl.ticks

  local state_ok = dcsctl.state == "in_mission" and not DCS.getPause()
  if not state_ok and job.allow_paused then
    state_ok = (dcsctl.state == "in_mission" or dcsctl.state == "paused")
  end
  assert(state_ok, "camera operation interrupted: mission stopped or paused")

  if job.kind == "view" then
    local after = job.api.LoGetCameraPosition()
    assert(type(after) == "table", "camera pose unavailable; load a rendered mission first")
    local switched = camera_poses_differ(job.before, after)
    if not switched and job.view_deadline and now < job.view_deadline then
      job.next_at = now + 0.04
      return false
    end
    if switched or job.view == "free-jump" or job.view == "map" then camera_view = job.view end
    return true, { view = job.view, command = job.command, switched = switched, pose = after }
  end

  if job.kind == "view_unit" then
    local pose = job.api.LoGetCameraPosition()
    assert(type(pose) == "table", "camera pose unavailable; load a rendered mission first")
    local nearest = camera_nearest_unit(job.api, pose.p)
    if nearest == job.unit then
      camera_view = job.view
      return true, { view = job.view, command = job.command, switched = true, pose = pose }
    end
    if job.steps == 0 then
      job.first_unit = nearest
    elseif nearest ~= job.first_unit then
      job.saw_other = true
    end
    if job.steps >= job.max_steps or (job.steps >= 2 and job.saw_other and nearest == job.first_unit) then
      error("unit '" .. tostring(job.unit) .. "' not reached after full pass in " .. tostring(job.view) .. " view")
    end
    job.steps = job.steps + 1
    job.api.LoSetCommand(job.command)
    job.next_at = now + 0.08
    return false
  end

  -- kind == "move"
  if job.phase == "readback" then
    return true, finish_move_job(job)
  end

  if job.phase == "yaw" then
    local curr = job.api.LoGetCameraPosition()
    assert(type(curr) == "table", "camera pose unavailable")
    local y = camera_yaw_pitch(curr.x)
    local delta = camera_wrap_deg(y - job.prev_angle)
    if job.orbit_mode then delta = -delta end
    job.accumulated = job.accumulated + delta
    job.prev_angle = y
    local reached = (job.yaw_target > 0 and job.accumulated >= job.yaw_target - 2.0)
      or (job.yaw_target < 0 and job.accumulated <= job.yaw_target + 2.0)
    if reached or now >= job.deadline then
      local ok_stop, err_stop = stop_camera_axis(job)
      if not ok_stop then error(err_stop) end
      job.applied_yaw = job.accumulated
      if start_move_phase(job, "pitch", curr, now) then return false end
      return true, finish_move_job(job)
    end
    job.next_at = now + 0.03
    return false
  end

  if job.phase == "pitch" then
    local curr = job.api.LoGetCameraPosition()
    assert(type(curr) == "table", "camera pose unavailable")
    local _, p = camera_yaw_pitch(curr.x)
    local delta = p - job.prev_angle
    if job.orbit_mode then delta = -delta end
    job.accumulated = job.accumulated + delta
    job.prev_angle = p
    local remaining = (job.pitch_target > 0)
      and (job.pitch_target - job.accumulated)
      or (job.accumulated - job.pitch_target)
    if remaining <= 1.5 or now >= job.deadline then
      local ok_stop, err_stop = stop_camera_axis(job)
      if not ok_stop then error(err_stop) end
      job.applied_pitch = job.accumulated
      if start_move_phase(job, "distance", curr, now) then return false end
      return true, finish_move_job(job)
    end
    if job.orbit_mode then
      job.api.LoSetCommand(2008, -math.max(-0.005, math.min(0.005, (job.pitch_target - job.accumulated) / 720)))
    end
    job.next_at = now + 0.08
    return false
  end

  if job.phase == "distance" then
    local curr = job.api.LoGetCameraPosition()
    assert(type(curr) == "table", "camera pose unavailable")
    local upos = assert(camera_unit_pos(job.api, job.target_unit_id) or job.target_unit_pos,
      "unit position unavailable for distance move")
    local d = camera_dist(curr.p, upos)
    local progress = d - job.prev_dist
    if math.abs(progress) > 0.05 then job.distance_progress_at = now end
    job.accumulated = job.accumulated + progress
    job.prev_dist = d
    local residual = job.distance_target - job.accumulated
    local remaining = math.abs(residual)
    job.distance_clamped = remaining > 0.8 and now - job.distance_progress_at >= 1.0
    if remaining <= 0.8 or job.distance_clamped or now >= job.deadline then
      local ok_stop, err_stop = stop_camera_axis(job)
      if not ok_stop then error(err_stop) end
      job.applied_distance = job.accumulated
      if start_move_phase(job, "zoom", curr, now) then return false end
      return true, finish_move_job(job)
    end
    local mag = camera_dist_mag(remaining, d)
    job.api.LoSetCommand(2009, residual > 0 and mag or -mag)
    job.next_at = now + 0.08
    return false
  end

  -- phase == "zoom"
  if job.zoom_remaining > 0 then
    job.api.LoSetCommand(job.zoom_cmd)
    job.zoom_remaining = job.zoom_remaining - 1
    job.zoom_sent = (job.zoom_sent or 0) + (job.zoom_steps > 0 and 1 or -1)
    job.next_at = now + 0.04
    return false
  end
  local ok_stop, err_stop = stop_camera_axis(job)
  if not ok_stop then error(err_stop) end
  return true, finish_move_job(job)
end

---Accepts pending connections and serves every client with a full request line (one request per connection).
local function pump()
  local server = dcsctl.server
  if not server then return end

  -- Accept any pending connections.
  while true do
    local client = server:accept()
    if not client then break end
    client:settimeout(0)
    dcsctl.clients[#dcsctl.clients + 1] = { sock = client, buf = "" }
  end

  -- Service connected clients (one request/line per connection, then close).
  local i = 1
  while i <= #dcsctl.clients do
    local cl = dcsctl.clients[i]
    if cl.camera_job then
      local job = cl.camera_job --[[@as DcsctlCameraJob]]
      local ok, done_or_err, res = pcall(step_camera_job, job)
      if not ok or done_or_err then
        local stopped, stop_err = stop_camera_axis(job)
        zoom_active = false
        if ok and stopped then
          respond(cl.sock, { ok = true, result = res })
        else
          respond(cl.sock, { ok = false,
            error = not ok and tostring(done_or_err) or tostring(stop_err) })
        end
        cl.sock:close()
        table.remove(dcsctl.clients, i)
      else
        i = i + 1
      end
    elseif cl.time_job then
      local job = cl.time_job --[[@as DcsctlTimeJob]]
      local ok, done_or_err, res = pcall(step_time_job, job)
      if not ok or done_or_err then
        time_active = false
        if ok then
          res = res --[[@as table]]
          emit_event("time_scale", { before = res.before, time_scale = res.time_scale })
          respond(cl.sock, { ok = true, result = res })
        else
          respond(cl.sock, { ok = false, error = tostring(done_or_err) })
        end
        cl.sock:close()
        table.remove(dcsctl.clients, i)
      else
        i = i + 1
      end
    elseif cl.zoom then
      local job = cl.zoom --[[@as DcsctlZoomJob]]
      if socket.gettime() >= job.next_at then
        ---Sends at most one zoom input this frame; failures still reach the stop command.
        ---@return nil
        local ok, err = pcall(function()
          assert(dcsctl.state == "in_mission" and not DCS.getPause(), "zoom interrupted: mission stopped or paused")
          assert(camera_hold ~= nil, "zoom interrupted: camera hold released")
          if job.reset then
            job.api.LoSetCommand(338)
          elseif job.remaining > 0 then
            job.api.LoSetCommand(334)
          end
        end)
        if not ok or (not job.reset and job.remaining == 0) then
          local stopped, stop_error = pcall(job.api.LoSetCommand, 335)
          zoom_active = false
          respond(cl.sock, { ok = ok and stopped, result = job.pose,
            error = not ok and tostring(err) or (not stopped and tostring(stop_error) or nil) })
          cl.sock:close()
          table.remove(dcsctl.clients, i)
        else
          if job.reset then
            job.reset = false
          else
            job.remaining = job.remaining - 1
          end
          job.next_at = socket.gettime() + 0.04
          i = i + 1
        end
      else
        i = i + 1
      end
    elseif cl.wait_job then
      local job = cl.wait_job --[[@as DcsctlWaitJob]]
      local ok, res = pcall(function()
        local hit = check_wait_job(job.until_set, job.after_seq)
        if hit then return hit end
        if socket.gettime() >= job.deadline then
          return {
            matched = nil,
            seq = dcsctl.event_seq,
            boot_id = dcsctl.boot_id,
            timed_out = true,
          }
        end
        return nil
      end)
      if not ok then
        respond(cl.sock, { ok = false, error = tostring(res) })
        cl.sock:close()
        table.remove(dcsctl.clients, i)
      elseif res then
        respond(cl.sock, { ok = true, result = res })
        cl.sock:close()
        table.remove(dcsctl.clients, i)
      else
        i = i + 1
      end
    else
      local line, err, partial = cl.sock:receive("*l")
      if line then
        local full = cl.buf .. line
        cl.buf = ""
        local ok, job = pcall(handle, cl.sock, full)
        if not ok then
          pcall(function() cl.sock:send('{"ok":false,"error":"internal"}\n') end)
        end
        if ok and job then
          if job.camera_job then
            ---@cast job DcsctlCameraJob
            cl.camera_job = job
          elseif job.wait_job then
            ---@cast job DcsctlWaitJob
            cl.wait_job = job
          elseif job.time_job then
            ---@cast job DcsctlTimeJob
            cl.time_job = job
          else
            ---@cast job DcsctlZoomJob
            cl.zoom = job
          end
          i = i + 1
        else
          cl.sock:close()
          table.remove(dcsctl.clients, i)
        end
      elseif err == "timeout" then
        if partial and #partial > 0 then
          cl.buf = cl.buf .. partial
        end
        i = i + 1
      else
        -- connection closed or errored before a full line
        cl.sock:close()
        table.remove(dcsctl.clients, i)
      end
    end
  end
end

--------------------------------------------------------------------------------
-- Startup
--------------------------------------------------------------------------------

--------------------------------------------------------------------------------
-- Disconnect warning cleanup
--
-- After onNetDisconnect, GameGUI.lua shows a modal WARNING (MsgWindow) on a later GUI frame, unless the code is
-- net.ERR_THATS_OKAY. It lives in GameGUI's own Lua state, which the hook reaches only through
-- net.dostring_in("gui"); that answers once the client is no longer connected. The window is hidden only when it is
-- MsgWindow's last window and shows exactly GameGUI's msgDisconnect text, so any other dialog stays up. Measured
-- 2026-11-03: with the kick warning up, graceful stop timed out every time; hidden, the client exited in ~11 s.
--------------------------------------------------------------------------------

---Fixed chunk for GameGUI's state: hides MsgWindow's last window if it shows the current disconnect warning.
---@type string
local CLEAR_DISCONNECT_WARNING = [[
local mw = package.loaded.MsgWindow
local last = mw and mw.handlerLastMsg
local window = last and last.window
if not (window and window:getVisible()) then return "none" end
local msg = rawget(_G, "msgDisconnect")
local box = window.editBoxMessage
if type(msg) ~= "string" or msg == "" or not box or box:getText() ~= msg then return "other" end
last:hide()
return "cleared"
]]

---Seconds after a disconnect during which its warning is looked for and hidden.
---@type number
local DIALOG_WATCH_SECONDS = 20

---While a disconnect watch runs, hides GameGUI's disconnect warning, checking every 0.25 s.
---@return nil
local function clear_disconnect_warning()
  if dcsctl.dialog_watch_until == 0 then return end
  local now = socket.gettime()
  if now > dcsctl.dialog_watch_until then
    dcsctl.dialog_watch_until = 0
    return
  end
  if now < dcsctl.dialog_next_check then return end
  dcsctl.dialog_next_check = now + 0.25
  local ok, result = pcall(net.dostring_in, "gui", CLEAR_DISCONNECT_WARNING)
  if ok and result == "cleared" then
    dcsctl.dialogs_cleared = dcsctl.dialogs_cleared + 1
    log_info("disconnect warning cleared join_id=" .. tostring(dcsctl.join_id))
  end
end

--- A single pump tick: services the socket and records liveness. Called from
--- whichever frame source is active for the current state (see tick_source).
---Re-applies the camera hold; failure cancels it and writes one error line.
---@return nil
local function tick()
  dcsctl.ticks = dcsctl.ticks + 1
  dcsctl.last_tick = os.clock()
  local ok, err = pcall(pump)
  if not ok then
    log_err("pump error: " .. tostring(err))
  end
  local cleared, clear_error = pcall(clear_disconnect_warning)
  if not cleared then
    dcsctl.dialog_watch_until = 0
    log_err("disconnect warning check failed: " .. tostring(clear_error))
  end
  if camera_hold then
    local applied, camera_error = pcall(camera_apply, camera_hold)
    if not applied then
      camera_hold = nil
      log_err("camera hold cleared: " .. tostring(camera_error))
    end
  end
end

---Loads the config, binds the listener and hooks the lobby-time UpdateManager tick.
local function start()
  load_config()
  local server, err = socket.bind(dcsctl.cfg.host, dcsctl.cfg.port)
  if not server then
    log_err("could not bind " .. dcsctl.cfg.host .. ":" .. dcsctl.cfg.port .. " (" .. tostring(err) .. ")")
    return
  end
  server:settimeout(0)
  dcsctl.server = server

  -- Lobby/menu tick: UpdateManager fires every GUI frame even with no mission
  -- loaded. require() (not dofile) so we share the instance the GUI drives.
  local ok, um = pcall(require, "UpdateManager")
  if ok and type(um) == "table" and type(um.add) == "function" then
    -- UserHooks registers UpdateManager, but the rendered client may not start
    -- application updates at the menu. DCS's own debriefing uses this initializer.
    local gui = require('dxgui')
    if type(gui.SetupApplicationUpdateCallback) == "function" then
      gui.SetupApplicationUpdateCallback()
    end
    um.add(function()
      -- Only pump here while out of sim; return false to stay registered.
      if dcsctl.tick_source == "update_manager" then tick() end
      return false
    end)
    log_info("lobby-time control enabled (UpdateManager)")
  else
    dcsctl.tick_source = "simulation_frame_only"
    log_err("UpdateManager unavailable; lobby-time control disabled (sim-frame only)")
  end

  log_info("listening on " .. dcsctl.cfg.host .. ":" .. dcsctl.cfg.port
    .. " [" .. dcsctl.tick_source .. "]")
end

start()

---DCS user callbacks of the hook.
---@type table<string, function>
local callbacks = {}

---Runs a callback body under pcall so a hook callback never raises into DCS.
---@param name string Callback name for error logs.
---@param fn function Callback body.
---@return nil
local function run_callback(name, fn)
  local ok, err = pcall(fn)
  if not ok then
    pcall(log_err, name .. " failed: " .. tostring(err))
  end
end

---Invalidates readiness before any mission load, including server-driven reloads.
---@return nil
function callbacks.onMissionLoadBegin()
  run_callback("onMissionLoadBegin", function()
    dcsctl.mission_loaded = false
    dcsctl.disconnect_observed = false
    emit_event("mission_load_begin")
  end)
end

---Records completed mission loading independently of FLY and logs the join for live proof.
---@return nil
function callbacks.onMissionLoadEnd()
  run_callback("onMissionLoadEnd", function()
    dcsctl.mission_loaded = true
    dcsctl.disconnect_observed = false
    log_info("onMissionLoadEnd join_id=" .. tostring(dcsctl.join_id))
    emit_event("mission_load_end")
  end)
end

---Sim-frame pump; also the fallback for headless and paused servers.
function callbacks.onSimulationFrame()
  -- Keep this fallback even during pause: headless servers have no GUI updates.
  -- Both sources run sequentially in this Lua state; a second non-blocking pump
  -- is harmless and ensures a paused server can still receive unpause.
  tick()
end

---Mission running: the sim tick takes over pumping.
---@return nil
function callbacks.onSimulationStart()
  run_callback("onSimulationStart", function()
    local was_joining = dcsctl.joining
    dcsctl.disconnect_observed = false
    dcsctl.joining = false
    dcsctl.state = "in_mission"
    if dcsctl.tick_source ~= "simulation_frame_only" then
      dcsctl.tick_source = "simulation_frame"
    end
    if was_joining then
      emit_event("join_end", { outcome = "sim_start", join_id = dcsctl.join_id })
    end
    emit_event("sim_start")
  end)
end

---Aborts any active deferred camera or zoom jobs on mission stop, sending stop/axis-zero first.
---@param reason string Error message sent to waiting clients.
---@return nil
local function abort_camera_jobs(reason)
  local i = 1
  while i <= #dcsctl.clients do
    local cl = dcsctl.clients[i]
    if cl.camera_job then
      stop_camera_axis(cl.camera_job)
      respond(cl.sock, { ok = false, error = reason })
      cl.sock:close()
      table.remove(dcsctl.clients, i)
    elseif cl.zoom then
      pcall(cl.zoom.api.LoSetCommand, 335)
      respond(cl.sock, { ok = false, error = reason })
      cl.sock:close()
      table.remove(dcsctl.clients, i)
    else
      i = i + 1
    end
  end
  zoom_active = false
end

---Aborts any active time.set job, replying with reason and closing its socket; sends no further input.
---@param reason string Error message sent to the waiting client.
---@return nil
local function abort_time_jobs(reason)
  local i = 1
  while i <= #dcsctl.clients do
    local cl = dcsctl.clients[i]
    if cl.time_job then
      pcall(respond, cl.sock, { ok = false, error = reason })
      pcall(cl.sock.close, cl.sock)
      table.remove(dcsctl.clients, i)
    else
      i = i + 1
    end
  end
  time_active = false
end

---Back at the lobby: clears any camera hold, aborts active jobs and resumes the UpdateManager pump.
---@return nil
function callbacks.onSimulationStop()
  run_callback("onSimulationStop", function()
    abort_camera_jobs("camera operation aborted: mission stopped")
    abort_time_jobs("time_scale operation aborted: mission stopped")
    camera_hold = nil
    camera_view = nil
    dcsctl.mission_loaded = false
    dcsctl.state = "at_lobby"
    if dcsctl.tick_source ~= "simulation_frame_only" then
      dcsctl.tick_source = "update_manager"
    end
    emit_event("sim_stop")
  end)
end

---Paused: the UpdateManager tick pumps (sim frames may stop on a rendered client).
function callbacks.onSimulationPause()
  run_callback("onSimulationPause", function()
    dcsctl.state = "paused"
    if dcsctl.tick_source ~= "simulation_frame_only" then
      dcsctl.tick_source = "update_manager"
    end
    emit_event("sim_pause")
  end)
end

---Resumed: the sim tick pumps again.
function callbacks.onSimulationResume()
  run_callback("onSimulationResume", function()
    dcsctl.state = "in_mission"
    if dcsctl.tick_source ~= "simulation_frame_only" then
      dcsctl.tick_source = "simulation_frame"
    end
    emit_event("sim_resume")
  end)
end

---The main menu is shown, including disconnects without simulation stop: releases mission state.
---@return nil
function callbacks.onShowMainInterface()
  run_callback("onShowMainInterface", function()
    abort_time_jobs("time_scale operation aborted: main menu shown")
    local was_joining = dcsctl.joining
    camera_hold = nil
    camera_view = nil
    dcsctl.joining = false
    dcsctl.mission_loaded = false
    dcsctl.state = "at_lobby"
    if was_joining then
      emit_event("join_end", { outcome = "disconnect", join_id = dcsctl.join_id })
    end
    emit_event("main_menu")
  end)
end

---Releases readiness and camera state on local disconnect even when no simulation ever started.
---@param reason_msg string DCS disconnect reason for the local client.
---@param err_code integer DCS network disconnect code.
---@return nil
function callbacks.onNetDisconnect(reason_msg, err_code)
  run_callback("onNetDisconnect", function()
    callbacks.onShowMainInterface()
    dcsctl.disconnect_observed = true
    dcsctl.joining = false
    dcsctl.last_disconnect = { join_id = dcsctl.join_id, code = err_code, reason = reason_msg }
    dcsctl.dialog_watch_until = socket.gettime() + DIALOG_WATCH_SECONDS
    dcsctl.dialog_next_check = 0
    log_info("onNetDisconnect readiness cleared join_id=" .. tostring(dcsctl.join_id)
      .. " code=" .. tostring(err_code))
    emit_event("net_disconnect", { reason = reason_msg, code = err_code })
  end)
end

---Invalidates the finished mission while the network connection transitions to another mission.
---@return nil
function callbacks.onNetMissionEnd()
  run_callback("onNetMissionEnd", function()
    dcsctl.mission_loaded = false
    emit_event("net_mission_end")
  end)
end

---Records a local network connection.
---@param id integer? Local player ID when supplied by DCS.
---@return nil
function callbacks.onNetConnect(id)
  run_callback("onNetConnect", function()
    emit_event("net_connect", id ~= nil and { id = id } or nil)
  end)
end

---Records a player joining the server.
---@param id integer Player ID.
---@return nil
function callbacks.onPlayerConnect(id)
  run_callback("onPlayerConnect", function()
    emit_event("player_connect", { id = id, name = pget(id, "name") })
  end)
end

---Records a player leaving the server.
---@param id integer Player ID.
---@param err_code integer? Disconnect code.
---@return nil
function callbacks.onPlayerDisconnect(id, err_code)
  run_callback("onPlayerDisconnect", function()
    emit_event("player_disconnect", { id = id, name = pget(id, "name") })
  end)
end

---Records a player slot change.
---@param id integer Player ID.
---@param side integer? Optional coalition override.
---@param slot string? Optional slot override.
---@return nil
function callbacks.onPlayerChangeSlot(id, side, slot)
  run_callback("onPlayerChangeSlot", function()
    emit_event("player_slot", {
      id = id,
      side = side ~= nil and side or pget(id, "side"),
      slot = slot ~= nil and slot or pget(id, "slot"),
    })
  end)
end

DCS.setUserCallbacks(callbacks)
