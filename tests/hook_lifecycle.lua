---Execute the actual GameGUI hook under standalone Lua 5.1 with mocked DCS/GUI/socket boundaries.
---Registers mock globals and modules, dispatches requests and asserts lifecycle/test-harness behavior; launches no DCS processes.

---Captured by the mocks: the hook's DCS callbacks, its UpdateManager function, the next request, the last reply.
---@type table<string, function>, fun(): boolean, table?, table
local callbacks, updater, pending, reply

---Last value passed to the DCS.setPause mock.
local paused = true

---Mock lfs: the config file is never found.
lfs = {writedir=function() return 'missing-test-config/' end}

---Mock log: writes nothing.
log = {INFO=1,ERROR=2,write=function() end}

---Mock net: decoding returns the pending request; encoding captures the reply.
net = {
  json2lua=function() local value=pending;pending=nil;return value end,
  lua2json=function(value) reply=value; return 'reply' end,
}

---Mock DCS: captures the user callbacks and the pause state.
DCS = {
  setUserCallbacks=function(value) callbacks=value end,
  setPause=function(value) paused=value end,
  getPause=function() return paused end,
}

---Simulated wall clock advances only when tests request another frame.
---@type number
local wallTime = 0

---Mock LuaSocket: a server whose accept() hands out one client per pending request.
package.preload.socket=function()
  return {gettime=function() return wallTime end, bind=function()
    return {settimeout=function() end,accept=function()
      if not pending then return nil end
      local request=pending
      pending=nil
      return {settimeout=function() end,receive=function() pending=request;return 'request' end,
              send=function() end,close=function() pending=nil end}
    end}
  end}
end

---Mock UpdateManager: captures the lobby-tick function.
package.preload.UpdateManager=function()
  return {add=function(value) updater=value end}
end

---True once the hook has set up rendered-client GUI updates.
local initialized=false

---Mock dxgui: records SetupApplicationUpdateCallback.
package.preload.dxgui=function()
  return {SetupApplicationUpdateCallback=function() initialized=true end}
end
dofile('hook/dcsctl_hook.lua')
assert(initialized, 'rendered-client GUI updates must be initialized')
pending={cmd='ping'};updater();assert(reply.ok and reply.result=='pong','menu ping')
callbacks.onSimulationStart()
pending={cmd='pause'};callbacks.onSimulationFrame();assert(paused,'pause requested')
callbacks.onSimulationPause()
pending={cmd='unpause'};updater();assert(not paused,'GUI updates service unpause')
-- A headless server may have no GUI ticks; preserve its simulation fallback.
pending={cmd='ping'};callbacks.onSimulationFrame();assert(reply.result=='pong','paused simulation fallback')
callbacks.onSimulationResume()
pending={cmd='ping'};callbacks.onSimulationFrame();assert(reply.result=='pong','resumed ping')

---Dispatches one request via the real hook's GUI pump and returns its captured reply.
---@param command string Hook verb to exercise.
---@param args table? Structured request arguments.
---@return table response Captured {ok, result?, error?} hook reply.
local function request(command, args)
  pending = {cmd = command, args = args or {}}
  reply = nil
  callbacks.onSimulationFrame()
  for _ = 1, 130 do
    if reply then break end
    wallTime = wallTime + 0.041
    callbacks.onSimulationFrame()
  end
  return reply
end

---Whether the mocked instance is currently a server.
---@type boolean
local isServer = false

---Whether the mocked instance has joined multiplayer.
---@type boolean
local isMultiplayer = false

---Mock local player ID, present only after connecting.
---@type integer?
local myPlayerId = nil

---Mock loaded mission name, absent at the main menu.
---@type string?
local missionName = nil

---Mock filename, which DCS can retain after a multiplayer disconnect.
---@type string?
local missionFilename = nil

---Reports the mock mission filename independently of the display name.
---@return string? filename Loaded mission or retained recorded-mission filename.
DCS.getMissionFilename = function() return missionFilename end

---Reports mock instance role.
---@return boolean server True on the dedicated-server mock.
DCS.isServer = function() return isServer end

---Reports mock network mode.
---@return boolean multiplayer True after the test toggles joined state.
DCS.isMultiplayer = function() return isMultiplayer end

---Reports a loaded mission for the briefing callback test.
---@return string mission Mock mission name.
DCS.getMissionName = function() return missionName end

---Reports the connected local player ID.
---@return integer? id Local player ID, or nil at the menu.
net.get_my_player_id = function() return myPlayerId end

---Validates the exact arguments used by the direct client-join handler.
---@param address string Server host:port.
---@param password string Server password.
---@return integer code Zero means request accepted by DCS.
net.start_client = function(address, password)
  assert(address == "127.0.0.1:10308" and password == "test-secret")
  return 0
end
assert(request("client.join", {host = "127.0.0.1", port = 10308, password = "test-secret"}).ok)
assert(not request("status").result.mission_loaded, "join begins unconfirmed")
callbacks.onMissionLoadEnd()
assert(request("status").result.mission_loaded, "load end confirms readiness before FLY")
callbacks.onMissionLoadBegin()
assert(not request("status").result.mission_loaded, "reload clears readiness")
callbacks.onMissionLoadEnd()
callbacks.onShowMainInterface()
assert(not request("status").result.mission_loaded, "disconnect to menu clears readiness without sim stop")
callbacks.onMissionLoadEnd()
isServer = true
isMultiplayer = true
assert(request("client.join", {host = "127.0.0.1", port = 10308, password = "test-secret"}).ok,
  "client menu may report isServer and isMultiplayer before joining")
assert(not request("status").result.mission_loaded, "new join clears stale load signal")
assert(request("status").result.join_id == 2, "new join has its own sequence")
callbacks.onMissionLoadEnd()
callbacks.onSimulationStop()
assert(not request("status").result.mission_loaded, "simulation stop clears readiness")
callbacks.onMissionLoadEnd()
callbacks.onNetDisconnect("connection closed", 0)
assert(not request("status").result.mission_loaded, "local network disconnect clears readiness")
callbacks.onMissionLoadEnd()
callbacks.onNetMissionEnd()
assert(not request("status").result.mission_loaded, "network mission end clears readiness")
isServer = false
myPlayerId = 2
assert(not request("client.join", {host = "127.0.0.1", port = 10308}).ok, "reject double join")
isServer = true
assert(not request("client.join", {host = "127.0.0.1", port = 10308}).ok, "reject server join")
myPlayerId = nil
isMultiplayer = false
missionName = "hosted mission"
assert(not request("client.join", {host = "127.0.0.1", port = 10308}).ok, "reject loaded mission")

---Counts actual disconnect calls; refusal must not touch the network.
---@type integer
local disconnects = 0

---Simulates the observed stop-network callback without clearing recorded-mission API fields.
---@return nil
net.stop_network = function()
  disconnects = disconnects + 1
  myPlayerId = 0
  isMultiplayer = false
  isServer = true
  missionName = "retained recording"
  missionFilename = "arbitrary-retained-path"
  callbacks.onNetDisconnect("", 0)
end

assert(request("client.leave").error:find("not connected"), "menu leave is an error")
isServer = false
isMultiplayer = true
myPlayerId = 2
callbacks.onMissionLoadEnd()
assert(not request("status").result.ready_to_join, "connected client cannot join")
assert(request("client.leave").ok and disconnects == 1, "leave requests network stop")
assert(request("status").result.ready_to_join, "disconnect permits retained mission fields")
assert(request("status").result.join_id == 2, "leave preserves join sequence")
assert(request("client.leave").error:find("not connected") and disconnects == 1, "second leave refused")
assert(request("client.join", {host = "127.0.0.1", port = 10308, password = "test-secret"}).ok,
  "join allowed after leave despite retained fields")
assert(request("status").result.join_id == 3 and not request("status").result.mission_loaded,
  "rejoin advances sequence and must load again")
assert(request("client.join", {host = "127.0.0.1", port = 10308}).error:find("already in progress"),
  "accepted join is in progress until its simulation starts or a disconnect ends it")
-- Ends the in-progress state without a disconnect, so the retained fields alone decide.
callbacks.onShowMainInterface()
assert(request("client.join", {host = "127.0.0.1", port = 10308}).error:find("mission is already loaded"),
  "accepted join consumes disconnect exception")
callbacks.onMissionLoadEnd()
myPlayerId = 0
callbacks.onNetDisconnect("kicked", 104)
assert(request("client.join", {host = "127.0.0.1", port = 10308, password = "test-secret"}).ok,
  "join allowed after server kick")
callbacks.onNetDisconnect("kicked", 104)
local acceptingStartClient = net.start_client
net.start_client = function() return 1 end
assert(request("client.join", {host = "127.0.0.1", port = 10308}).error:find("rejected"),
  "DCS rejection is reported")
net.start_client = acceptingStartClient
assert(request("client.join", {host = "127.0.0.1", port = 10308, password = "test-secret"}).ok,
  "rejected request keeps disconnect exception for retry")
callbacks.onNetDisconnect("kicked", 104)
callbacks.onMissionLoadBegin()
assert(not request("client.join", {host = "127.0.0.1", port = 10308}).ok,
  "new single-player mission load invalidates disconnect exception")
callbacks.onNetDisconnect("kicked", 104)
callbacks.onMissionLoadEnd()
assert(not request("client.join", {host = "127.0.0.1", port = 10308}).ok,
  "loaded single-player mission invalidates disconnect exception")
missionName = nil
missionFilename = "single-player.miz"
callbacks.onShowMainInterface()
assert(not request("client.join", {host = "127.0.0.1", port = 10308}).ok, "filename alone protects loaded mission")

-- Failed accepted join (wrong password): DCS accepts the request, then onNetDisconnect arrives with code 100.
missionFilename = "retained.trk"
callbacks.onNetDisconnect("", 0)
local first = request("client.join", {host = "127.0.0.1", port = 10308, password = "test-secret"})
assert(first.ok, "join allowed after disconnect")
local joinId = first.result.join_id
local inProgress = request("status").result
assert(inProgress.joining and not inProgress.ready_to_join, "status reports the join in progress")
assert(request("client.join", {host = "127.0.0.1", port = 10308, password = "test-secret"}).error
  :find("already in progress"), "second join refused while one is in progress")
assert(request("status").result.join_id == joinId, "refused join uses no join_id")
callbacks.onNetDisconnect("Invalid password", 100)
local failed = request("status").result
assert(not failed.joining and failed.ready_to_join, "failed join ends the in-progress state")
assert(failed.last_disconnect.join_id == joinId and failed.last_disconnect.code == 100
  and failed.last_disconnect.reason == "Invalid password", "failure recorded under its own join_id")
local retry = request("client.join", {host = "127.0.0.1", port = 10308, password = "test-secret"})
assert(retry.ok and retry.result.join_id == joinId + 1, "retry after failed accepted join, with a new join_id")
callbacks.onMissionLoadEnd()
callbacks.onSimulationStart()
assert(not request("status").result.joining, "started simulation ends the in-progress state")
assert(request("status").result.last_disconnect.join_id == joinId, "older failure keeps its own join_id")

-- Disconnect warning: GameGUI's WARNING lives in its own Lua state, reached through net.dostring_in("gui").

---Fake GameGUI state: a MsgWindow last window and GameGUI's msgDisconnect.
---@type table, boolean, string, integer
local warningWindow, warningVisible, warningText, guiCalls = nil, false, "", 0
warningWindow = {
  ---@return boolean visible Whether the fake window is showing.
  getVisible = function() return warningVisible end,
  editBoxMessage = {
    ---@return string text Fake message text.
    getText = function() return warningText end,
  },
}

---Fake GameGUI global environment for the hook's fixed chunk.
---@type table
local gameGui = {
  rawget = rawget,
  type = type,
  package = {loaded = {MsgWindow = {handlerLastMsg = {
    window = warningWindow,
    ---Simulates MsgWindow's handler:hide(), the OK button's action.
    ---@return nil
    hide = function() warningVisible = false end,
  }}}},
}
gameGui._G = gameGui

---Runs the hook's chunk in the fake GameGUI state.
---@param state string Target Lua state.
---@param chunk string Lua source to execute.
---@return string result The chunk's return value.
net.dostring_in = function(state, chunk)
  assert(state == "gui", "disconnect warning lives in the GUI state")
  guiCalls = guiCalls + 1
  local fn = assert(loadstring(chunk))
  setfenv(fn, gameGui)
  return fn()
end

---Advances simulated time and runs one lobby GUI tick.
---@param seconds number Time to advance first.
---@return nil
local function lobbyTick(seconds)
  wallTime = wallTime + seconds
  updater()
end

callbacks.onSimulationStop()
myPlayerId = 0
gameGui.msgDisconnect = "Kicked\n\nby test"
warningText = "Some other warning"
warningVisible = true
callbacks.onNetDisconnect("by test", 104)
lobbyTick(0)
assert(guiCalls == 1 and warningVisible, "a dialog with other text stays up")
gameGui.msgDisconnect = nil
lobbyTick(0.3)
assert(warningVisible, "no GameGUI disconnect message: nothing is cleared")
gameGui.msgDisconnect = "Kicked\n\nby test"
lobbyTick(0.1)
assert(guiCalls == 2, "checks are paced at 0.25 s")
warningText = "Kicked\n\nby test"
lobbyTick(0.2)
assert(not warningVisible and request("status").result.dialogs_cleared == 1, "disconnect warning cleared")
warningVisible = true
lobbyTick(0.3)
assert(not warningVisible and request("status").result.dialogs_cleared == 2, "a repeated warning is cleared too")
local callsBefore = guiCalls
lobbyTick(21)
lobbyTick(0.3)
warningVisible = true
lobbyTick(0.3)
assert(warningVisible and guiCalls == callsBefore, "the watch ends 20 s after the disconnect")
net.dostring_in = function() error("not connected") end
callbacks.onNetDisconnect("", 0)
lobbyTick(0.3)
assert(request("ping").result == "pong", "a failing GUI-state call never breaks the pump")
net.dostring_in = nil
warningVisible = false
isServer = true
isMultiplayer = true
myPlayerId = 1
assert(not request("client.leave").ok and disconnects == 1, "server leave refused without network change")

---Connected test player IDs.
---@return integer[] ids Two mock clients.
net.get_player_list = function() return {2, 3} end

---Returns duplicate names to verify unambiguous numeric-ID fallback.
---@param id integer Queried player ID.
---@param attr string Requested player attribute.
---@return string? value Shared name, or nil for unknown attributes.
net.get_player_info = function(id, attr)
  if attr == "name" then return "same" end
end

---Checks server-side forced-slot arguments.
---@param id integer Exact player ID.
---@param side integer Coalition number.
---@param slot string Slot identifier, including multicrew seat suffix.
---@return boolean accepted True when the slot request is accepted.
net.force_player_slot = function(id, side, slot)
  assert(id == 2 and side == 2 and slot == "101_2")
  return true
end
assert(not request("players.force_slot", {player = "same", side = 2, slot = "101_2"}).ok, "duplicate name rejected")
assert(request("players.force_slot", {player = 2, side = 2, slot = "101_2"}).result.player_id == 2)
assert(not request("players.force_slot", {player = 99, side = 2, slot = "101_2"}).ok, "unknown player rejected")

---Counts direct multiplayer spawn requests.
---@type integer
local spawns = 0

---Requests a player spawn without access to the separate GameGUI module state.
---@return nil
net.spawn_player = function() spawns = spawns + 1 end

isServer = false
isMultiplayer = true
missionName = "test"
assert(request("mission.start").ok and spawns == 1 and not paused,
  "connected MP FLY must spawn directly when BriefingDialog is unavailable")

---Tracks whether the single-player GUI FLY callback was invoked.
---@type boolean
local flew = false

---GUI-state dialogs, deliberately absent from the hook's package state.
---@type table
local guiPackage = {loaded = {ChoiceOfRoleDialog = {
  ---@return boolean visible Whether the role picker is showing.
  getVisible = function() return true end,
  ---@param row integer Zero-based role row.
  selectRow = function(row) assert(row == 2) end,
  ---@return nil
  onChange_Start = function() assert(not flew); spawns = spawns + 1 end,
}, BriefingDialog = {
  ---Simulates FLY accepting the chosen slot and closing the briefing.
  ---@return nil
  Fly_onChange = function() flew = true end,
}}}

---Executes the FLY chunk in a separate GUI package state.
---@param state string Target Lua state.
---@param chunk string Lua source to execute.
---@return string result The remote chunk's return value.
net.dostring_in = function(state, chunk)
  assert(state == 'gui', 'FLY must run in the GUI state')
  local fn = assert(loadstring(chunk))
  setfenv(fn, {package = guiPackage})
  return fn()
end
isMultiplayer = false
local selection = request("mission.role_select", {role_row = 2})
local start = request("mission.start")
assert(selection.ok and selection.result.role_row == 2 and start.ok and flew and spawns == 2,
  "single-player role selection and FLY callback")
print('hook lifecycle and harness checks passed')

---Current camera pose returned by the fake Export API.
---@type table?
local cameraPose

---Counts pose writes, F11 commands, zoom writes and hold-error log lines.
---@type integer, integer, integer, integer
local poseWrites, viewCommands, zoomWrites, cameraErrors = 0, 0, 0, 0

---All LoSetCommand IDs sent in the current test block.
---@type integer[]
local allCommands = {}

---Mock world units returned by LoGetWorldObjects("units").
---@type table<integer, table>
local worldUnits = {}

---Optional per-frame camera updater for simulating DCS view switches and closed-loop rotations.
---@type (fun(cmd: integer): nil)?
local onViewCommand = nil

---Optional per-frame tick callback for simulating continuous rotation in unit views.
---@type (fun(): nil)?
local onCameraTick = nil

---External zoom command history and optional injected failure.
---@type integer[], integer?
local zoomCommands, failCommand = {}, nil

---Makes the pose setter raise to exercise one-shot hold cancellation.
---@type boolean
local failCamera = false

---Fake rendered camera API; all movement stays in this Lua process.
---@type table
local cameraExport = {
  ---Stores a camera transform or simulates loss of the rendered camera.
  ---@param pose table Requested transform.
  ---@return nil
  LoSetCameraPosition = function(pose)
    if failCamera then error('camera unavailable') end
    cameraPose = pose
    poseWrites = poseWrites + 1
  end,
  ---Reads the most recently stored transform.
  ---@return table? pose Mock camera transform.
  LoGetCameraPosition = function()
    if onCameraTick then onCameraTick() end
    return cameraPose
  end,
  ---Lists mock world units.
  ---@param kind string? Object category.
  ---@return table<integer, table> units Mock units.
  LoGetWorldObjects = function(kind)
    return worldUnits
  end,
  ---Records external inputs and can fail one selected command.
  ---@param command integer DCS view command ID.
  ---@param value number? Unused command value.
  ---@return nil
  LoSetCommand = function(command, value)
    allCommands[#allCommands + 1] = command
    if onViewCommand then onViewCommand(command, value) end
    if command == 158 then
      viewCommands = viewCommands + 1
    elseif command == 338 or command == 334 or command == 335 or command == 336 or command == 337 then
      zoomCommands[#zoomCommands + 1] = command
      zoomWrites = zoomWrites + 1
      if command == failCommand then error('injected zoom failure') end
    end
  end,
}

---Captures camera failures to verify they are logged once per cancelled hold.
---@param tag string Logger tag.
---@param level integer Log level.
---@param message string Logged text.
---@return nil
log.write = function(tag, level, message)
  if message:find('camera hold cleared', 1, true) then cameraErrors = cameraErrors + 1 end
end

for _, verb in ipairs({'camera.set', 'camera.get', 'camera.release', 'camera.zoom'}) do
  local response = request(verb)
  assert(not response.ok and response.error:find('rendered client'), 'reject missing Export API')
end
_G.Export = cameraExport

---World origin used for camera position and zero-direction rejection.
---@type table
local origin = {x = 0, y = 0, z = 0}

---North-looking unit direction with east to the right.
---@type table
local north = {x = 1, y = 0, z = 0}

---Reply to the initial set, used to verify the returned read-back pose.
---@type table
local cameraResult = request('camera.set', {position = origin, target = north})
assert(cameraResult.ok and cameraResult.result == cameraPose, 'return read-back pose')
assert(cameraPose.x.x == 1 and cameraPose.y.y == 1 and cameraPose.z.z == 1, 'north/up/east basis')
assert(viewCommands == 1 and poseWrites >= 2 and zoomWrites == 0, 'hold begins with one F11 command')
---Pose-write count at the start of the next frame/release assertion.
---@type integer
local beforeWrites = poseWrites
callbacks.onSimulationPause()
updater()
assert(poseWrites == beforeWrites + 1, 'paused GUI tick holds camera')
callbacks.onSimulationFrame()
assert(poseWrites == beforeWrites + 2, 'sim-frame fallback holds camera')
callbacks.onSimulationResume()
assert(request('camera.get').result.holding, 'get reports hold')
assert(request('camera.set', {position = origin, forward = {x = 0, y = 0, z = 2}}).ok)
assert(viewCommands == 1 and cameraPose.x.z == 1 and cameraPose.z.x == -1, 'update hold without re-entering F11')

---Paced zoom must leave the hook responsive and never issue two inputs in one instant.
zoomCommands = {}
pending = {cmd = 'camera.zoom', args = {position = origin, forward = north, zoom_steps = 2}}
reply = nil
callbacks.onSimulationFrame()
assert(reply == nil and #zoomCommands == 0, 'zoom reply deferred until inputs finish')
callbacks.onSimulationFrame()
assert(#zoomCommands == 0, 'F11 settling delay does not block or issue input')
assert(request('ping').result == 'pong', 'other requests served during zoom')
wallTime = wallTime + 0.251
callbacks.onSimulationFrame()
assert(#zoomCommands == 1 and zoomCommands[1] == 338, 'reset after settling')
callbacks.onSimulationFrame()
assert(#zoomCommands == 1, 'same-time frame cannot accelerate zoom')
for _ = 1, 3 do
  wallTime = wallTime + 0.041
  callbacks.onSimulationFrame()
end
assert(#zoomCommands == 4 and zoomCommands[4] == 335 and reply.ok, 'paced inputs finish with stop')

for _, steps in ipairs({0, 18, 100}) do
  zoomCommands = {}
  local result = request('camera.zoom', {position = origin, forward = north, zoom_steps = steps})
  assert(result.ok and #zoomCommands == steps + 2, 'complete paced sequence')
  assert(zoomCommands[1] == 338 and zoomCommands[#zoomCommands] == 335, 'reset and stop')
  for i = 2, #zoomCommands - 1 do assert(zoomCommands[i] == 334, 'zoom in step') end
end
zoomCommands = {}
beforeWrites = poseWrites
paused = true
callbacks.onSimulationPause()
assert(not request('camera.zoom', {position = origin, forward = north, zoom_steps = 18}).ok)
assert(#zoomCommands == 0 and poseWrites == beforeWrites + 1, 'paused refusal preserves hold and zoom')
assert(request('camera.release').result.paused and #zoomCommands == 0, 'paused release reports no reset')
paused = false
callbacks.onSimulationResume()
assert(request('camera.set', {position = origin, forward = north}).ok)
for _, command in ipairs({338, 334}) do
  zoomCommands = {}
  failCommand = command
  assert(not request('camera.zoom', {position = origin, forward = north, zoom_steps = 2}).ok)
  assert(zoomCommands[#zoomCommands] == 335, 'stop even after reset/step failure')
end
failCommand = nil
for _, steps in ipairs({-1, 101, 1.5, true, '1', math.huge, 0/0}) do
  zoomCommands = {}
  assert(not request('camera.zoom', {position = origin, forward = north, zoom_steps = steps}).ok)
  assert(#zoomCommands == 0, 'invalid steps have no zoom effects')
end

for _, args in ipairs({
  {}, {position = origin}, {position = origin, target = north, forward = north},
  {position = origin, forward = origin}, {position = origin, target = origin},
  {position = origin, forward = {x = 0, y = 1, z = 0}},
  {position = origin, forward = {x = 0, y = -1, z = 0}},
  {position = origin, forward = {x = math.huge, y = 0, z = 0}},
  {position = origin, forward = {x = 0/0, y = 0, z = 0}},
  {position = {x = false, y = 0, z = 0}, forward = north},
  {position = origin, forward = north, zoom = 1.1},
  {position = origin, forward = north, zoom = -1.1},
  {position = origin, forward = north, zoom = 0/0},
}) do
  assert(not request('camera.set', args).ok, 'reject invalid camera arguments')
end
assert(request('camera.get').result.holding, 'invalid request preserves existing hold')
---Last transform before releasing the hold, which must remain unchanged.
---@type table?
local releasedPose = cameraPose
assert(not request('camera.release').result.holding, 'release reports hold cleared')
beforeWrites = poseWrites
callbacks.onSimulationFrame()
assert(cameraPose == releasedPose and poseWrites == beforeWrites, 'release leaves view in place')
assert(not request('camera.get').result.holding, 'get reports release')
assert(request('camera.set', {position = origin, forward = {x = 1e300, y = 1e300, z = 1e300}}).ok,
  'large finite directions normalise without overflow')
assert(viewCommands == 3)
callbacks.onSimulationStop()
assert(not request('camera.get').result.holding, 'mission stop clears hold')
assert(request('camera.set', {position = origin, forward = north}).ok)
failCamera = true
callbacks.onSimulationFrame()
callbacks.onSimulationFrame()
assert(cameraErrors == 1 and not request('camera.get').result.holding, 'setter failure cancels and logs once')
failCamera = false

-- camera.view and camera.move fake-GUI checks
callbacks.onSimulationResume()
paused = false

-- Helper to build an upright pose at (px, py, pz) with yaw in degrees.
local function makePose(px, py, pz, yawDeg)
  local r = math.rad(yawDeg)
  local fwd = {x = math.cos(r), y = 0, z = math.sin(r)}
  local right = {x = -fwd.z, y = 0, z = fwd.x}
  return {x = fwd, y = {x = 0, y = 1, z = 0}, z = right, p = {x = px, y = py, z = pz}}
end

worldUnits = {
  [1] = {UnitName = 'Alpha', Position = {x = 100, y = 0, z = 0}},
  [2] = {UnitName = 'Bravo', Position = {x = 500, y = 0, z = 0}},
  [3] = {UnitName = 'Charlie', Position = {x = 900, y = 0, z = 0}},
}
local cycleIdx = 1
onViewCommand = function(cmd)
  if cmd == 8 then
    local p = worldUnits[cycleIdx].Position
    cameraPose = makePose(p.x - 30, p.y + 10, p.z, 0)
    cycleIdx = (cycleIdx % #worldUnits) + 1
  elseif cmd == 15 then
    cameraPose = makePose(0, 25000, 0, 0)
  elseif cmd == 158 then
    cameraPose = makePose(10, 20, 30, 0)
  elseif cmd == 26 then
    cycleIdx = 1
  end
end

-- View switch + camera.get view tracking + no-op weapon switched=false
cameraPose = makePose(0, 0, 0, 0)
local vMap = request('camera.view', {view = 'map'})
assert(vMap.ok and vMap.result.switched and vMap.result.command == 15, 'map view switched')
assert(request('camera.get').result.view == 'map', 'camera.get reports last view')
local vWeapon = request('camera.view', {view = 'weapon'})
assert(vWeapon.ok and not vWeapon.result.switched, 'weapon with no pose change reports switched=false')
assert(request('camera.get').result.view == 'map', 'failed/no-op switch keeps previous view')

-- Paused refusal for camera.view
paused = true
assert(not request('camera.view', {view = 'external'}).ok, 'camera.view refused when paused')
paused = false

-- Unknown unit fails before anything moves
allCommands = {}
local badUnit = request('camera.view', {view = 'external', unit = 'Missing-Unit'})
assert(not badUnit.ok and badUnit.error:find('Missing-Unit', 1, true), 'unknown unit refused')
assert(#allCommands == 0, 'unknown unit sends no commands')

-- Unit cycle success
local vUnit = request('camera.view', {view = 'external', unit = 'Bravo'})
assert(vUnit.ok and vUnit.result.switched and request('camera.get').result.view == 'external', 'unit cycle finds Bravo')

-- Unit cycle failure after full pass (e.g. ground view only cycles Alpha/Charlie, never Bravo)
onViewCommand = function(cmd)
  if cmd == 10 then
    local idx = (cycleIdx % 2 == 1) and 1 or 3
    local p = worldUnits[idx].Position
    cameraPose = makePose(p.x - 20, p.y + 5, p.z, 0)
    cycleIdx = cycleIdx + 1
  elseif cmd == 26 then
    cycleIdx = 1
  end
end
local vFail = request('camera.view', {view = 'ground', unit = 'Bravo'})
assert(not vFail.ok and vFail.error:find('Bravo', 1, true), 'unit cycle fails with unit name after full pass')

-- Distance refusal in cockpit / static (no unit orbit)
onViewCommand = function(cmd)
  if cmd == 7 or cmd == 150 then cameraPose = makePose(100, 10, 0, 0) end
end
assert(request('camera.view', {view = 'cockpit'}).ok)
local distRefused = request('camera.move', {distance = 10})
assert(not distRefused.ok and distRefused.error:find('distance move is only supported', 1, true), 'distance refused in cockpit')

-- Closed-loop unit-view orbit rotate (positive yaw = orbit right -> look turns left) + pitch (2008) + distance (2009) + stop always sent
local rotatingYaw, rotatingPitch, orbitDist = 0, 0, 40
local yawActive, pitchDir, distDir = false, 0, 0
local lastCmdVal = {}
onViewCommand = function(cmd, val)
  lastCmdVal[#lastCmdVal + 1] = {cmd = cmd, val = val}
  if cmd == 8 then
    cameraPose = makePose(100 - orbitDist, 10, 0, 0)
  elseif cmd == 33 then
    yawActive = true
  elseif cmd == 214 then
    yawActive = false
    if pitchDir > 0 then pitchDir = 0 end
  elseif cmd == 2008 then
    -- DCS mouse input is a displacement impulse: replaying a held value overshoots.
    pitchDir = (val or 0) * 720
  elseif cmd == 209 then
    pitchDir = 0
  elseif cmd == 2009 then
    distDir = val or 0
  end
end
onCameraTick = function()
  if yawActive then
    -- Orbit right = look direction turns left (negative look yaw)
    rotatingYaw = rotatingYaw - 15
    cameraPose = makePose(100 - orbitDist, 10, 0, rotatingYaw)
  elseif pitchDir ~= 0 then
    -- +val orbits down -> look pitches up (+), -val orbits up -> look pitches down (-)
    rotatingPitch = rotatingPitch + pitchDir
    pitchDir = 0
    local ry, rp = math.rad(rotatingYaw), math.rad(rotatingPitch)
    local fwd = {x = math.cos(rp) * math.cos(ry), y = math.sin(rp), z = math.cos(rp) * math.sin(ry)}
    cameraPose = {x = fwd, y = {x = 0, y = 1, z = 0}, z = {x = -fwd.z, y = 0, z = fwd.x}, p = cameraPose.p}
  elseif distDir ~= 0 then
    -- Symmetric mouse impulses; a large minimum magnitude cannot converge.
    orbitDist = orbitDist + distDir * math.max(134, orbitDist * 12)
    distDir = 0
    cameraPose = makePose(100 - orbitDist, 10, 0, rotatingYaw)
  end
end
assert(request('camera.view', {view = 'external'}).ok)
allCommands = {}
lastCmdVal = {}
local moveUnit = request('camera.move', {yaw = 45, pitch = -20, distance = 20})
assert(moveUnit.ok, 'unit move succeeded')
assert(moveUnit.result.applied.yaw >= 43, 'orbit yaw +45 achieved: ' .. tostring(moveUnit.result.applied.yaw))
assert(math.abs(moveUnit.result.applied.pitch + 20) <= 2, 'orbit pitch -20 achieved: ' .. tostring(moveUnit.result.applied.pitch))
assert(math.abs(moveUnit.result.applied.distance - 20) <= 1, 'orbit distance +20 achieved: ' .. tostring(moveUnit.result.applied.distance))
local reverseMove = request('camera.move', {pitch = 15, distance = -20})
assert(reverseMove.ok and math.abs(reverseMove.result.applied.pitch - 15) <= 2, 'reverse orbit pitch converges')
assert(math.abs(reverseMove.result.applied.distance + 20) <= 1, 'reverse orbit distance converges')
assert(moveUnit.result.applied.fov_readback == false and moveUnit.result.applied.zoom_steps_sent == 0, 'fov_readback reported false')
assert(lastCmdVal[#lastCmdVal].cmd == 2009 and lastCmdVal[#lastCmdVal].val == 0, 'stop 2009 0 sent on completion')

-- A stationary radial readback must report a limit instead of consuming the deadline.
local savedCameraTick = onCameraTick
onCameraTick = nil
local clampedMove = request('camera.move', {distance = 20})
assert(clampedMove.ok and clampedMove.result.applied.distance_clamped, 'radial stall reported')
onCameraTick = savedCameraTick
distDir = 0

-- Stop 214 always sent when interrupted (paused mid-move)
allCommands = {}
yawActive = false
pending = {cmd = 'camera.move', args = {yaw = 90}}
reply = nil
callbacks.onSimulationFrame()
assert(reply == nil and yawActive, 'move started')
paused = true
wallTime = wallTime + 0.041
callbacks.onSimulationFrame()
assert(reply and not reply.ok and allCommands[#allCommands] == 214, 'stop 214 sent on pause interruption')
paused = false

-- onSimulationStop aborts active camera job, sends stop (209), and replies with error
allCommands = {}
pending = {cmd = 'camera.move', args = {pitch = -20}}
reply = nil
callbacks.onSimulationFrame()
assert(reply == nil and pitchDir ~= 0, 'pitch move active before stop')
callbacks.onSimulationStop()
assert(reply and not reply.ok and reply.error:find('mission stopped', 1, true), 'onSimulationStop replies with error')
assert(allCommands[#allCommands] == 2008, 'onSimulationStop clears mouse pitch impulse')
callbacks.onSimulationStart()
onViewCommand = nil
onCameraTick = nil

-- F11 move math (deferred 1-frame readback, works while paused, updates hold, clamps pitch, distance backward)
assert(request('camera.set', {position = {x = 0, y = 10, z = 0}, forward = {x = 1, y = 0, z = 0}}).ok)
paused = true
callbacks.onSimulationPause()
pending = {cmd = 'camera.move', args = {yaw = 90, pitch = 95, distance = 10}}
reply = nil
updater()
assert(reply == nil, 'F11 move defers readback by one frame')
wallTime = wallTime + 0.041
updater()
assert(reply and reply.ok, 'F11 move allowed while paused and completes on next frame')
assert(math.abs(reply.result.applied.yaw - 90) < 0.1, 'F11 yaw +90 turns east')
assert(math.abs(reply.result.applied.pitch - 89) < 0.1, 'F11 pitch clamped to 89')
assert(math.abs(reply.result.applied.distance - 10) < 0.1, 'F11 distance moves backward along forward')
assert(request('camera.get').result.holding and math.abs(cameraPose.p.z) < 1.0, 'F11 hold updated')
paused = false
callbacks.onSimulationResume()

---Reports a dedicated server even with an Export-shaped table to test explicit rejection.
---@return boolean dedicated Always true for this negative test.
DCS.isDedicatedServer = function() return true end
assert(not request('camera.set', {position = origin, forward = north}).ok, 'dedicated server rejected')
assert(not request('camera.get').ok and not request('camera.release').ok, 'all verbs reject dedicated server')
print('hook camera checks passed')

--------------------------------------------------------------------------------
-- lua.exec: file steps read by the hook, the chunk name, and the code path.
--------------------------------------------------------------------------------

---Writes Lua text to a temp file, so a file step has something real to read.
---@param text string Exact bytes to write.
---@return string path Path of the created file.
local function luaFile(text)
  local path = os.tmpname()
  local file = assert(io.open(path, 'wb'))
  file:write(text)
  file:close()
  return path
end

---Base name of a path, the form a chunk name cites.
---@param path string Any path.
---@return string name Final component.
local function baseName(path)
  return path:match('[^/\\]+$')
end

-- gui-local runs the compiled chunk in this state, so the file read, the chunk
-- name and the returned JSON are all observable without a mission.
local bom = string.char(239, 187, 191)
local good = luaFile(bom .. 'print("loaded-file")\nreturn 7, "seven"')
local exec = request('lua.exec', { file = good, state = 'gui-local' })
assert(exec.ok, 'a file step runs')
assert(exec.result.state == 'gui-local', 'the state is reported')
assert(exec.result.json:find('"ok":true', 1, true), 'the inner json reports success: ' .. exec.result.json)
assert(exec.result.json:find('"values":[7,"seven"]', 1, true), 'the BOM did not break the chunk: ' .. exec.result.json)
assert(exec.result.json:find('loaded-file', 1, true), 'print output is captured: ' .. exec.result.json)

local broken = luaFile('return )')
local bad = request('lua.exec', { file = broken, state = 'gui-local' })
-- the hook compiles the chunk itself, so a compile failure is the step's own
-- error: it is answered inside the json, not as a hook failure.
assert(bad.ok, 'the hook answers for a file that does not compile')
assert(bad.result.json:find('"phase":"compile"', 1, true), 'the compile phase is reported: ' .. bad.result.json)
assert(bad.result.json:find(baseName(broken), 1, true), 'the chunk name cites the file: ' .. bad.result.json)

local both = request('lua.exec', { code = 'return 1', file = good, state = 'gui-local' })
assert(not both.ok and both.error:find('mutually exclusive', 1, true), 'code and file are exclusive')
local missing = request('lua.exec', { file = good .. '-missing', state = 'gui-local' })
assert(not missing.ok and missing.error:find('cannot open', 1, true), 'a missing file is refused: ' .. tostring(missing.error))
assert(not request('lua.exec', { state = 'gui-local' }).ok, 'code is still required with no file')

local code = request('lua.exec', { code = 'return 3', state = 'gui-local' })
assert(code.ok and code.result.json:find('"count":1', 1, true), 'the code path is unchanged: ' .. code.result.json)
assert(request('lua.exec', { code = 'return 1', name = '=mine', state = 'gui-local' }).ok, 'an explicit name is kept')
print('hook lua.exec checks passed')

--------------------------------------------------------------------------------
-- Event ring, boot_id, events and wait
--------------------------------------------------------------------------------

local st0 = request('status')
assert(st0.ok and type(st0.result.boot_id) == 'string' and #st0.result.boot_id > 0, 'status has boot_id')
assert(type(st0.result.event_seq) == 'number' and st0.result.event_seq > 0, 'status has event_seq')
local bootId = st0.result.boot_id

-- New callbacks emit events with data and increment seq monotonically.
local seqBefore = st0.result.event_seq
net.get_player_info = function(id, attr)
  if id == 7 and attr == 'name' then return 'Pilot7' end
  if id == 7 and attr == 'side' then return 2 end
  if id == 7 and attr == 'slot' then return 'F-16C_1' end
  return nil
end
callbacks.onNetConnect(1)
callbacks.onPlayerConnect(7)
callbacks.onPlayerChangeSlot(7)
callbacks.onPlayerDisconnect(7, 0)
local evRes = request('events', { after_seq = seqBefore })
assert(evRes.ok and evRes.result.boot_id == bootId, 'events returns boot_id')
assert(evRes.result.seq == seqBefore + 4, 'seq rose by 4: ' .. tostring(evRes.result.seq))
assert(#evRes.result.events == 4, '4 new events returned')
assert(evRes.result.events[1].name == 'net_connect' and evRes.result.events[1].data.id == 1)
assert(evRes.result.events[2].name == 'player_connect' and evRes.result.events[2].data.name == 'Pilot7')
assert(evRes.result.events[3].name == 'player_slot' and evRes.result.events[3].data.slot == 'F-16C_1')
assert(evRes.result.events[4].name == 'player_disconnect' and evRes.result.events[4].data.id == 7)

-- Immediate match on wait for an event already in the ring after after_seq.
local imm = request('wait', { ['until'] = { 'player_slot' }, after_seq = seqBefore, timeout = 5 })
assert(imm.ok and imm.result.matched and imm.result.matched.name == 'player_slot', 'wait matches old event in ring')
assert(imm.result.boot_id == bootId and imm.result.seq == seqBefore + 4)

-- Wait with no after_seq ignores older events in the ring and waits for a new one.
pending = { cmd = 'wait', args = { ['until'] = { 'player_slot' }, timeout = 5 } }
reply = nil
callbacks.onSimulationFrame()
assert(reply == nil, 'wait without after_seq must not match old player_slot in ring')
callbacks.onPlayerChangeSlot(7)
callbacks.onSimulationFrame()
assert(reply and reply.ok and reply.result.matched and reply.result.matched.seq == seqBefore + 5,
  'wait without after_seq matches newly emitted event')

-- Synchronous callback during an action is captured by seq_before.
local origLoadMission = net.load_mission
net.load_mission = function()
  callbacks.onMissionLoadBegin()
  return true
end
local loadRes = request('mission.load', { path = 'test.miz' })
net.load_mission = origLoadMission
assert(loadRes.ok and loadRes.result.event_seq == seqBefore + 5,
  'mission.load returns event_seq captured before net.load_mission')
local syncMatch = request('wait', { ['until'] = { 'mission_load_begin' }, after_seq = loadRes.result.event_seq, timeout = 1 })
assert(syncMatch.ok and syncMatch.result.matched and syncMatch.result.matched.name == 'mission_load_begin',
  'event fired synchronously inside mission.load is not missed')

-- Wait answers on a later callback (deferred wait_job).
local waitSeq = imm.result.seq
pending = { cmd = 'wait', args = { ['until'] = { 'sim_pause' }, after_seq = waitSeq, timeout = 5 } }
reply = nil
callbacks.onSimulationFrame()
assert(reply == nil, 'wait stays open before matching event')
callbacks.onSimulationPause()
callbacks.onSimulationFrame()
assert(reply and reply.ok and reply.result.matched and reply.result.matched.name == 'sim_pause',
  'wait answers on matching callback')

-- Wait times out at deadline.
local pauseSeq = reply.result.seq
pending = { cmd = 'wait', args = { ['until'] = { 'sim_resume' }, after_seq = pauseSeq, timeout = 0.5 } }
reply = nil
callbacks.onSimulationFrame()
assert(reply == nil, 'wait stays open before deadline')
wallTime = wallTime + 0.6
callbacks.onSimulationFrame()
assert(reply and reply.ok and reply.result.timed_out == true and reply.result.matched == nil,
  'wait reports timed_out at deadline')

-- Ring wraps at 64, seq only rises, and stale after_seq returns gap=true.
local beforeWrap = request('events').result.seq
for _ = 1, 70 do
  callbacks.onSimulationPause()
end
local afterWrap = request('events')
assert(afterWrap.ok and afterWrap.result.seq == beforeWrap + 70, 'seq only rises across wrap')
assert(#afterWrap.result.events == 64, 'ring holds at most 64 events: ' .. tostring(#afterWrap.result.events))
assert(afterWrap.result.events[1].seq == afterWrap.result.seq - 63, 'oldest seq is seq - 63')
local gapReply = request('wait', { ['until'] = { 'sim_resume' }, after_seq = beforeWrap, timeout = 1 })
assert(gapReply.ok and gapReply.result.gap == true and gapReply.result.oldest_seq == afterWrap.result.events[1].seq,
  'stale after_seq returns gap=true with oldest_seq')

-- Several open waits at once: each answers independently when its event arrives.
local multiSeq = afterWrap.result.seq
local replies = {}
local origLua2json = net.lua2json
net.lua2json = function(value)
  replies[#replies + 1] = value
  return origLua2json(value)
end
pending = { cmd = 'wait', args = { ['until'] = { 'sim_resume' }, after_seq = multiSeq, timeout = 5 } }
callbacks.onSimulationFrame()
pending = { cmd = 'wait', args = { ['until'] = { 'net_mission_end' }, after_seq = multiSeq, timeout = 5 } }
callbacks.onSimulationFrame()
assert(#replies == 0, 'neither concurrent wait answered yet')
callbacks.onNetMissionEnd()
callbacks.onSimulationFrame()
assert(#replies == 1 and replies[1].result.matched.name == 'net_mission_end', 'second wait answered first')
callbacks.onSimulationResume()
callbacks.onSimulationFrame()
assert(#replies == 2 and replies[2].result.matched.name == 'sim_resume', 'first wait answered second')
net.lua2json = origLua2json

-- A callback that throws does not break DCS or pump.
local origGetModelTime = DCS.getModelTime
DCS.getModelTime = function() error('boom in callback') end
callbacks.onSimulationPause()
DCS.getModelTime = origGetModelTime
local pingAfterErr = request('ping')
assert(pingAfterErr.ok and pingAfterErr.result == 'pong', 'pump survives throwing callback')
print('hook event checks passed')

--------------------------------------------------------------------------------
-- Single-player time scale: time.get, time.set, refusals, abort, events, status
--------------------------------------------------------------------------------

---Supported rungs of the fake DCS ladder, mirroring the live probe (no ceiling below 1000).
---@type number[]
local timeLadder = {}
for k = 6, 1, -1 do timeLadder[#timeLadder + 1] = 1 / 2 ^ k end
for v = 1, 20 do timeLadder[#timeLadder + 1] = v end
for v = 30, 100, 10 do timeLadder[#timeLadder + 1] = v end
for v = 200, 2000, 100 do timeLadder[#timeLadder + 1] = v end

---Current rung index of the fake multiplier (index of 1x).
---@type integer
local timeIndex = 7

---Commands sent this frame; applied when the next frame starts (unless paused, as DCS queues them).
---@type integer[]
local timeQueued = {}

---Every time command sent in the current test block.
---@type integer[]
local timeSent = {}

---When true the fake ignores every input, like an unresponsive sim.
---@type boolean
local timeStalled = false

---Fake GUI Export API for model time acceleration.
---@type table
local timeExport = {
  ---Records one input; it takes effect on the next frame.
  ---@param command integer 53 (up), 191 (down) or 246 (reset).
  ---@return nil
  LoSetCommand = function(command)
    timeSent[#timeSent + 1] = command
    timeQueued[#timeQueued + 1] = command
  end,
  ---Reads the fake multiplier.
  ---@return number scale Current multiplier.
  LoGetModelTimeAcceleration = function() return timeLadder[timeIndex] end,
}

---Applies queued inputs the way DCS does on a new unpaused frame.
---@return nil
local function timeApply()
  if paused or timeStalled then return end
  for _, command in ipairs(timeQueued) do
    if command == 53 then
      timeIndex = math.min(timeIndex + 1, #timeLadder)
    elseif command == 191 then
      timeIndex = math.max(timeIndex - 1, 1)
    elseif command == 246 then
      timeIndex = 7
    end
  end
  timeQueued = {}
end

---Hook's own simulation-frame callback, wrapped so each frame applies the previous frame's inputs.
---@type function
local hookFrame = callbacks.onSimulationFrame
callbacks.onSimulationFrame = function()
  timeApply()
  hookFrame()
end

---Counts how many commands of one ID were sent in this block.
---@param id integer Command ID.
---@return integer count Number sent.
local function timeCount(id)
  local n = 0
  for _, command in ipairs(timeSent) do if command == id then n = n + 1 end end
  return n
end

DCS.isDedicatedServer = nil
---Single-player mock for this block.
---@return boolean multiplayer Always false unless a test overrides it.
DCS.isMultiplayer = function() return false end
---Fake model clock.
---@return number t Model time.
DCS.getModelTime = function() return 42 end
---Fake real clock.
---@return number t Real time.
DCS.getRealTime = function() return 7 end
paused = false
_G.Export = timeExport
callbacks.onSimulationStop()
assert(request('status').result.time_scale == nil, 'status.time_scale is nil at the lobby')
assert(request('time.get').error == 'time_scale requires a loaded single-player mission', 'lobby get refused')
callbacks.onSimulationStart()

local tget = request('time.get')
assert(tget.ok and tget.result.time_scale == 1 and tget.result.paused == false
  and tget.result.model_time == 42 and tget.result.real_time == 7, 'time.get reads multiplier and clocks')
assert(request('status').result.time_scale == 1, 'status.time_scale populated in a single-player mission')

-- 1 -> 4 steps up with 53 only, confirmed by read-back.
local seqBefore = request('events').result.seq
timeSent = {}
local up = request('time.set', {factor = 4})
assert(up.ok and up.result.before == 1 and up.result.time_scale == 4 and up.result.steps_sent == 3,
  'set 4 from 1: ' .. tostring(up.error))
assert(timeCount(53) == 3 and timeCount(191) == 0 and timeCount(246) == 0, 'three 53 inputs only')
assert(type(up.result.elapsed) == 'number' and up.result.elapsed > 0, 'elapsed reported')
local evs = request('events', {after_seq = seqBefore}).result.events
local found = false
for _, ev in ipairs(evs) do
  if ev.name == 'time_scale' and ev.data.before == 1 and ev.data.time_scale == 4 then found = true end
end
assert(found, 'time_scale event emitted with before and time_scale')

-- 4 -> 1 resets with a single 246.
timeSent = {}
local reset = request('time.set', {factor = 1})
assert(reset.ok and reset.result.before == 4 and reset.result.time_scale == 1 and reset.result.steps_sent == 1,
  'reset to 1')
assert(#timeSent == 1 and timeSent[1] == 246, 'reset uses 246 only')

-- 1 -> 0.25 steps down with 191.
timeSent = {}
local down = request('time.set', {factor = 0.25})
assert(down.ok and down.result.time_scale == 0.25 and timeCount(191) == 2 and #timeSent == 2, 'set 0.25 from 1')

-- 0.25 -> 30 crosses 1x: 246 first, then 53 up the ladder (1 -> 2..20 -> 30 is 20 rungs).
timeSent = {}
local cross = request('time.set', {factor = 30})
assert(cross.ok and cross.result.time_scale == 30 and timeSent[1] == 246 and timeCount(53) == 20
  and cross.result.steps_sent == 21, 'crossing 1x resets first')
assert(request('time.set', {factor = 1}).ok, 'back to 1')

-- Already at target: no input, immediate reply.
timeSent = {}
local same = request('time.set', {factor = 1})
assert(same.ok and same.result.steps_sent == 0 and same.result.elapsed == 0 and same.result.before == 1
  and #timeSent == 0, 'no-op at target')

-- Unsupported factors are refused before any input.
timeSent = {}
for _, bad in ipairs({0, -2, 0.3, 25, 1100, 1 / 128, 'fast'}) do
  local r = request('time.set', {factor = bad})
  assert(not r.ok and r.error:find('unsupported time_scale factor', 1, true) and r.error:find('supported:', 1, true),
    'refuse factor ' .. tostring(bad))
end
assert(not request('time.set', {}).ok, 'missing factor refused')
assert(#timeSent == 0, 'no input sent for unsupported factors')

-- Paused: get works, set refused.
paused = true
callbacks.onSimulationPause()
local pget = request('time.get')
assert(pget.ok and pget.result.paused == true and pget.result.time_scale == 1, 'time.get works while paused')
assert(request('status').result.time_scale == 1, 'status.time_scale readable while paused')
local pset = request('time.set', {factor = 2})
assert(pset.error == 'setting time_scale requires an unpaused mission' and #timeSent == 0, 'paused set refused: ' .. tostring(pset.error) .. ' sent=' .. #timeSent)
paused = false
callbacks.onSimulationResume()

-- Multiplayer and dedicated-server refusals.
DCS.isMultiplayer = function() return true end
assert(request('time.set', {factor = 2}).error
  == 'time_scale requires single player; multiplayer sessions cannot change time acceleration', 'MP refused')
assert(request('time.get').error:find('single player', 1, true), 'MP get refused')
assert(request('status').result.time_scale == nil, 'status.time_scale nil in MP')
DCS.isMultiplayer = function() return false end
DCS.isDedicatedServer = function() return true end
assert(request('time.set', {factor = 2}).error == 'time_scale requires a single-player client', 'server refused')
assert(request('status').result.time_scale == nil, 'status.time_scale nil on a server')
DCS.isDedicatedServer = nil
_G.Export = nil
assert(request('time.get').error == 'time_scale requires a rendered client', 'no Export refused')
_G.Export = timeExport
assert(#timeSent == 0, 'refusals send no input')

-- Concurrent job refused; abort on onSimulationStop replies with an error.
pending = {cmd = 'time.set', args = {factor = 8}}
reply = nil
callbacks.onSimulationFrame()
assert(reply == nil, 'set 8 is deferred')
local second = request('time.set', {factor = 2})
assert(second.error == 'another time_scale operation is in progress', 'concurrent set refused')
-- the request() helper answered the second client; the first job is still open
local replies = {}
local origLua2jsonT = net.lua2json
net.lua2json = function(value) replies[#replies + 1] = value; return origLua2jsonT(value) end
callbacks.onSimulationStop()
net.lua2json = origLua2jsonT
assert(#replies >= 1 and not replies[1].ok and replies[1].error == 'time_scale operation aborted: mission stopped',
  'abort on onSimulationStop')
callbacks.onSimulationStart()
timeQueued = {}
timeIndex = 7

-- A stalled sim fails cleanly instead of hanging.
timeStalled = true
local stalled = request('time.set', {factor = 2})
assert(not stalled.ok and stalled.error:find('stalled', 1, true), 'stalled read-back fails: ' .. tostring(stalled.error))
timeStalled = false
timeQueued = {}
assert(request('time.set', {factor = 2}).ok, 'next set allowed after a failure')
assert(request('time.set', {factor = 1}).ok, 'reset after stall test')
callbacks.onSimulationFrame = hookFrame
print('hook time_scale checks passed')
